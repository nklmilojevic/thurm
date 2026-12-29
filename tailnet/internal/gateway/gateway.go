// Package gateway serves the daemon's protocol to admitted tailnet callers over a WebSocket.
//
// A client opens GET /v1/connect and upgrades it; binary messages then carry the daemon's
// byte stream (length-prefixed postcard frames) unchanged, in both directions. The browser
// client, when served, is on every other path.
package gateway

import (
	"context"
	"errors"
	"io"
	"log"
	"net"
	"net/http"
	"net/url"
	"path"
	"strings"
	"sync"
	"time"

	"github.com/coder/websocket"

	"github.com/nklmilojevic/thurm/tailnet/internal/admit"
	"github.com/nklmilojevic/thurm/tailnet/internal/ingress"
)

// ConnectPath is thurm_proto::tailnet::CONNECT_PATH.
const ConnectPath = "/v1/connect"

const (
	shareCookieName = "thurm_share"
	shareIDLen      = 22
)

func validShareID(id string) bool {
	if len(id) != shareIDLen {
		return false
	}
	for i := 0; i < len(id); i++ {
		b := id[i]
		if !((b >= 'A' && b <= 'Z') || (b >= 'a' && b <= 'z') || (b >= '0' && b <= '9') || b == '_' || b == '-') {
			return false
		}
	}
	return true
}

type noStoreWriter struct {
	http.ResponseWriter
	wroteHeader bool
}

func (w *noStoreWriter) WriteHeader(code int) {
	if !w.wroteHeader {
		w.Header().Set("Cache-Control", "no-store")
		w.wroteHeader = true
	}
	w.ResponseWriter.WriteHeader(code)
}

func (w *noStoreWriter) Write(p []byte) (int, error) {
	if !w.wroteHeader {
		w.Header().Set("Cache-Control", "no-store")
		w.wroteHeader = true
	}
	return w.ResponseWriter.Write(p)
}

func (w *noStoreWriter) Unwrap() http.ResponseWriter {
	return w.ResponseWriter
}

// Identify tells who sent a request.
type Identify func(r *http.Request) (admit.Caller, error)

// Gateway proxies admitted callers to the daemon.
type Gateway struct {
	// Via names the listener in the principal: "node", "host" or "serve".
	Via      string
	Identify Identify
	// Policy returns the current admission policy (it changes with the settings).
	Policy func() admit.Policy
	// Dial connects to the daemon's socket.
	Dial func(ctx context.Context) (net.Conn, error)
	Logf func(format string, args ...any)

	// Origin is the one browser origin allowed, such as https://thurm.tail1234.ts.net; empty
	// allows none. Requests must be addressed to it too.
	Origin string
	// Web serves the browser client on every other path; nil serves none, which is 404.
	Web http.Handler

	mu    sync.Mutex
	conns map[*websocket.Conn]*trackedConn
	// servers tracks active HTTP servers by listener so Close / CloseListener tear down Keep-Alive connections.
	servers map[net.Listener]*http.Server
	// shares tracks active share IDs (22-char URL-safe base64) pushed by the daemon.
	shares map[string]struct{}
	// epoch counts CloseAll/Close calls: a caller admitted before one is not proxied after it.
	epoch uint64
	// browserEpoch counts browser teardown/disable transitions so mid-handshake browser upgrades fail track().
	browserEpoch uint64
	closed       bool
}

type trackedConn struct {
	ws          *websocket.Conn
	isBrowser   bool
	shareID     string
	cancel      context.CancelFunc
	closeDaemon func()
	closeOnce   sync.Once
}

func (tc *trackedConn) kick(reason string) {
	tc.closeOnce.Do(func() {
		// Close daemon immediately so no bytes can reach the daemon after Close/CloseAll/CloseBrowsers,
		// while closing the WebSocket asynchronously before cancelling NetConn's ctx so the peer receives
		// StatusGoingAway instead of a raw TCP EOF (and idle peers never stall callers for 5s).
		if tc.closeDaemon != nil {
			tc.closeDaemon()
		}
		if tc.ws != nil {
			go func() {
				_ = tc.ws.Close(websocket.StatusGoingAway, reason)
				if tc.cancel != nil {
					tc.cancel()
				}
			}()
		} else if tc.cancel != nil {
			tc.cancel()
		}
	})
}

func (tc *trackedConn) finishNormal() {
	tc.closeOnce.Do(func() {
		if tc.cancel != nil {
			tc.cancel()
		}
		if tc.closeDaemon != nil {
			tc.closeDaemon()
		}
		if tc.ws != nil {
			_ = tc.ws.Close(websocket.StatusNormalClosure, "")
		}
	})
}

func (g *Gateway) logf(format string, args ...any) {
	if g.Logf != nil {
		g.Logf(format, args...)
	} else {
		log.Printf(format, args...)
	}
}

// SetBrowser sets the browser origin allowed and the client served to it (nil: none). It may
// change while serving.
func (g *Gateway) SetBrowser(origin string, web http.Handler) {
	g.mu.Lock()
	defer g.mu.Unlock()
	if g.Web != nil && web == nil {
		g.browserEpoch++
	}
	g.Origin, g.Web = origin, web
}

// ShareActive reports whether id is a syntactically valid, currently active share ID.
func (g *Gateway) ShareActive(id string) bool {
	g.mu.Lock()
	defer g.mu.Unlock()
	return g.shareActiveLocked(id)
}

func (g *Gateway) shareActiveLocked(id string) bool {
	if !validShareID(id) {
		return false
	}
	_, ok := g.shares[id]
	return ok
}

// SetShares replaces the active share ID set and closes WebSockets for any removed share IDs.
func (g *Gateway) SetShares(ids []string) {
	next := make(map[string]struct{}, len(ids))
	for _, id := range ids {
		if validShareID(id) {
			next[id] = struct{}{}
		}
	}
	g.mu.Lock()
	var removed []string
	for id := range g.shares {
		if _, ok := next[id]; !ok {
			removed = append(removed, id)
		}
	}
	g.shares = next
	g.mu.Unlock()
	for _, id := range removed {
		g.CloseShare(id, "share revoked")
	}
}

// CloseShare closes every tracked WebSocket for shareID while leaving other connections untouched.
func (g *Gateway) CloseShare(shareID, reason string) {
	if shareID == "" {
		return
	}
	g.mu.Lock()
	var toClose []*trackedConn
	for ws, tc := range g.conns {
		if tc.shareID == shareID {
			toClose = append(toClose, tc)
			delete(g.conns, ws)
		}
	}
	g.mu.Unlock()
	for _, tc := range toClose {
		tc.kick(reason)
	}
}

// ServeHTTP answers /v1/connect, the browser client when Web is set, and 404 elsewhere so the
// endpoint is easy to tell apart.
func (g *Gateway) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	g.mu.Lock()
	origin, web, closed, browserEpoch := g.Origin, g.Web, g.closed, g.browserEpoch
	g.mu.Unlock()
	if closed {
		http.Error(w, "tailscale serving is off", http.StatusServiceUnavailable)
		return
	}
	// A browser reaches only the node's own address: a page on another name (a DNS rebinding
	// one, say) gets nothing. Apps (no Origin) are not held to it, as before browsers came.
	browser := r.URL.Path != ConnectPath || r.Header.Get("Origin") != ""
	if origin != "" && browser && !sameHost(r.Host, origin) {
		g.logf("%s: %s: refused host %q", g.Via, r.RemoteAddr, r.Host)
		http.Error(w, "forbidden: this address is not the node's", http.StatusForbidden)
		return
	}
	if r.URL.Path != ConnectPath {
		if web == nil {
			http.NotFound(w, r)
			return
		}
		caller, _, _, polErr, ok := g.identifyCaller(w, r)
		if !ok {
			return
		}
		if shareID, isSharePath := strings.CutPrefix(r.URL.Path, "/s/"); isSharePath {
			if !g.ShareActive(shareID) {
				if polErr != nil {
					g.logf("%s: refused %s (%s): inactive or invalid share %q", g.Via, caller.LoginName, caller.Node, shareID)
					http.Error(w, "forbidden: invalid or expired share", http.StatusForbidden)
					return
				}
				http.NotFound(w, r)
				return
			}
			// The page's own origin decides where its WebSocket may connect: a page loaded as
			// NAME., NAME:443 or in other letters goes to the canonical address first.
			if u, err := url.Parse(origin); err == nil && origin != "" && r.Host != u.Host {
				http.Redirect(w, r, origin+r.URL.RequestURI(), http.StatusPermanentRedirect)
				return
			}
			r2 := r.Clone(r.Context())
			u2 := *r.URL
			u2.Path = "/"
			u2.RawPath = ""
			r2.URL = &u2
			if r.Method == http.MethodGet || r.Method == http.MethodHead {
				http.SetCookie(w, &http.Cookie{
					Name:     shareCookieName,
					Value:    shareID,
					Path:     "/",
					HttpOnly: true,
					SameSite: http.SameSiteStrictMode,
					Secure:   strings.HasPrefix(origin, "https://"),
				})
			}
			web.ServeHTTP(&noStoreWriter{ResponseWriter: w}, r2)
			return
		}
		if polErr != nil {
			admitted := false
			cleanPath := path.Clean("/" + r.URL.Path)
			if strings.HasPrefix(cleanPath, "/assets/") {
				if c, err := r.Cookie(shareCookieName); err == nil && g.ShareActive(c.Value) {
					admitted = true
				}
			}
			if !admitted {
				g.logf("%s: refused %s (%s): %v", g.Via, caller.LoginName, caller.Node, polErr)
				http.Error(w, polErr.Error(), http.StatusForbidden)
				return
			}
		}
		// The page's own origin decides where its WebSocket may connect: a page loaded as
		// NAME., NAME:443 or in other letters goes to the canonical address first.
		if u, err := url.Parse(origin); err == nil && origin != "" && r.Host != u.Host {
			http.Redirect(w, r, origin+r.URL.RequestURI(), http.StatusPermanentRedirect)
			return
		}
		web.ServeHTTP(w, r)
		return
	}
	caller, pol, epoch, polErr, ok := g.identifyCaller(w, r)
	if !ok {
		return
	}
	// Apps send no Origin. A browser page sends its own, and only when the browser client
	// is enabled (web != nil) may the node's own page connect; the daemon is not dialed for
	// any other.
	reqOrigin := r.Header.Get("Origin")
	isBrowser := reqOrigin != ""
	if isBrowser && (web == nil || reqOrigin != origin) {
		g.logf("%s: refused %s: browser origin %q", g.Via, caller.LoginName, reqOrigin)
		http.Error(w, "forbidden: this page may not connect", http.StatusForbidden)
		return
	}
	q := r.URL.Query()
	var shareID string
	var isOwner bool
	if q.Has("share_id") {
		vals := q["share_id"]
		if len(vals) != 1 || web == nil || !g.ShareActive(vals[0]) {
			g.logf("%s: refused %s (%s): inactive or invalid share", g.Via, caller.LoginName, caller.Node)
			http.Error(w, "forbidden: invalid or expired share", http.StatusForbidden)
			return
		}
		shareID = vals[0]
	} else {
		if polErr != nil {
			g.logf("%s: refused %s (%s): %v", g.Via, caller.LoginName, caller.Node, polErr)
			http.Error(w, polErr.Error(), http.StatusForbidden)
			return
		}
		isOwner = pol.IsOwner(caller)
	}
	daemon, err := g.Dial(r.Context())
	if err != nil {
		g.logf("%s: daemon unreachable: %v", g.Via, err)
		http.Error(w, "the Thurm daemon is not reachable", http.StatusServiceUnavailable)
		return
	}
	p := ingress.FromCaller(caller, g.Via)
	p.IsOwner = isOwner
	p.ShareID = shareID
	if err := ingress.Write(daemon, p); err != nil {
		daemon.Close()
		http.Error(w, "the Thurm daemon is not reachable", http.StatusServiceUnavailable)
		return
	}
	// The Origin check above is the only one, so the library's own is off.
	// Browser clients (`web/*` + `thurm-web`) negotiate app-level deflate (`CAP_DEFLATE` /
	// `CAP_DEFLATE_V2`), so WebSocket permessage-deflate stays disabled by default to avoid
	// double-compression; peers without app-level deflate may opt in explicitly.
	acceptOpts := &websocket.AcceptOptions{
		InsecureSkipVerify: true,
		CompressionMode:    websocket.CompressionDisabled,
	}
	if r.URL.Query().Get("ws_deflate") == "1" || r.Header.Get("X-Thurm-WS-Deflate") == "1" {
		acceptOpts.CompressionMode = websocket.CompressionNoContextTakeover
	}
	ws, err := websocket.Accept(w, r, acceptOpts)
	if err != nil {
		daemon.Close()
		return
	}
	ws.SetReadLimit(-1)
	ctx, cancel := context.WithCancel(context.Background())
	var daemonOnce sync.Once
	closeDaemon := func() { daemonOnce.Do(func() { _ = daemon.Close() }) }
	tc := &trackedConn{
		ws:          ws,
		isBrowser:   isBrowser,
		shareID:     shareID,
		cancel:      cancel,
		closeDaemon: closeDaemon,
	}
	if !g.trackEntry(tc, epoch, browserEpoch) {
		// Serving was turned off, or who may connect changed, while this caller was admitted.
		cancel()
		ws.Close(websocket.StatusGoingAway, "access changed")
		closeDaemon()
		return
	}
	defer g.untrackEntry(tc)
	g.logf("%s: admitted %s (%s)", g.Via, caller.LoginName, caller.Node)

	conn := websocket.NetConn(ctx, ws, websocket.MessageBinary)
	pipeWebSocket(conn, daemon, tc)
	tc.finishNormal()
}

// sameHost reports whether a Host header names origin's host: case aside, with or without the
// scheme's default port and a final dot.
func sameHost(host, origin string) bool {
	u, err := url.Parse(origin)
	if err != nil {
		return false
	}
	def := "443"
	if u.Scheme == "http" {
		def = "80"
	}
	norm := func(h string) string {
		name, port, err := net.SplitHostPort(h)
		if err != nil {
			name, port = h, ""
		}
		if port == "" {
			port = def
		}
		return strings.ToLower(strings.TrimSuffix(name, ".")) + ":" + port
	}
	return norm(host) == norm(u.Host)
}

// identifyCaller identifies the caller and checks it against the policy without yet rejecting on
// policy failure so share routes can decide whether an active share token admits the caller.
func (g *Gateway) identifyCaller(w http.ResponseWriter, r *http.Request) (admit.Caller, admit.Policy, uint64, error, bool) {
	g.mu.Lock()
	closed := g.closed
	g.mu.Unlock()
	if closed {
		http.Error(w, "tailscale serving is off", http.StatusServiceUnavailable)
		return admit.Caller{}, admit.Policy{}, 0, nil, false
	}
	caller, err := g.Identify(r)
	if err != nil {
		g.logf("%s: %s: not identified: %v", g.Via, r.RemoteAddr, err)
		http.Error(w, "forbidden: the caller could not be identified", http.StatusForbidden)
		return admit.Caller{}, admit.Policy{}, 0, nil, false
	}
	g.mu.Lock()
	closed = g.closed
	epoch := g.epoch
	g.mu.Unlock()
	if closed {
		http.Error(w, "tailscale serving is off", http.StatusServiceUnavailable)
		return admit.Caller{}, admit.Policy{}, 0, nil, false
	}
	pol := g.Policy()
	return caller, pol, epoch, pol.Check(caller), true
}

// authorize identifies the caller and checks it against the policy, answering 403 when either
// refuses (or 503 if the gateway is closed). It returns the caller, whether the same policy
// snapshot verified the caller as the owner, the epoch the caller is admitted at, and ok.
func (g *Gateway) authorize(w http.ResponseWriter, r *http.Request) (admit.Caller, bool, uint64, bool) {
	caller, pol, epoch, err, ok := g.identifyCaller(w, r)
	if !ok {
		return admit.Caller{}, false, 0, false
	}
	if err != nil {
		g.logf("%s: refused %s (%s): %v", g.Via, caller.LoginName, caller.Node, err)
		http.Error(w, err.Error(), http.StatusForbidden)
		return admit.Caller{}, false, 0, false
	}
	return caller, pol.IsOwner(caller), epoch, true
}

// Close marks the gateway closed permanently, closes all tracked HTTP servers (terminating
// idle Keep-Alive connections), and closes all tracked WebSockets.
func (g *Gateway) Close(reason string) {
	g.mu.Lock()
	g.closed = true
	g.epoch++
	g.browserEpoch++
	conns := g.conns
	g.conns = nil
	servers := g.servers
	g.servers = nil
	g.mu.Unlock()
	for _, srv := range servers {
		_ = srv.Close()
	}
	for _, tc := range conns {
		tc.kick(reason)
	}
}

// CloseAll drops every proxied connection (e.g. policy narrowed); the daemon sees each client
// go away, while the gateway keeps serving new requests.
func (g *Gateway) CloseAll(reason string) {
	g.mu.Lock()
	conns := g.conns
	g.conns = nil
	g.epoch++
	g.browserEpoch++
	g.mu.Unlock()
	for _, tc := range conns {
		tc.kick(reason)
	}
}

// CloseListener stops the HTTP server bound to ln (terminating idle Keep-Alive connections on
// that listener) and closes ln without closing the rest of the gateway.
func (g *Gateway) CloseListener(ln net.Listener) {
	if ln == nil {
		return
	}
	g.mu.Lock()
	srv := g.servers[ln]
	delete(g.servers, ln)
	g.mu.Unlock()
	if srv != nil {
		_ = srv.Close()
	}
	_ = ln.Close()
}

// CloseBrowsers increments browserEpoch and closes active browser and share WebSockets while
// leaving native app connections untouched.
func (g *Gateway) CloseBrowsers(reason string) {
	g.mu.Lock()
	g.browserEpoch++
	var toClose []*trackedConn
	for ws, tc := range g.conns {
		if tc.isBrowser || tc.shareID != "" {
			toClose = append(toClose, tc)
			delete(g.conns, ws)
		}
	}
	g.mu.Unlock()
	for _, tc := range toClose {
		tc.kick(reason)
	}
}

// track registers a connection admitted at epoch/browserEpoch, unless closed or invalidated.
func (g *Gateway) track(ws *websocket.Conn, epoch, browserEpoch uint64, isBrowser bool) bool {
	return g.trackEntry(&trackedConn{ws: ws, isBrowser: isBrowser}, epoch, browserEpoch)
}

func (g *Gateway) trackEntry(tc *trackedConn, epoch, browserEpoch uint64) bool {
	g.mu.Lock()
	defer g.mu.Unlock()
	if g.closed || epoch != g.epoch || (tc.isBrowser && (g.Web == nil || browserEpoch != g.browserEpoch)) {
		return false
	}
	if tc.shareID != "" && (g.Web == nil || browserEpoch != g.browserEpoch || !g.shareActiveLocked(tc.shareID)) {
		return false
	}
	if g.conns == nil {
		g.conns = map[*websocket.Conn]*trackedConn{}
	}
	g.conns[tc.ws] = tc
	return true
}

func (g *Gateway) untrackEntry(tc *trackedConn) {
	g.mu.Lock()
	defer g.mu.Unlock()
	if g.conns[tc.ws] == tc {
		delete(g.conns, tc.ws)
	}
}

// pipeWebSocket copies both ways until either side ends, finishes closing the session
// (unless kick() already initiated a StatusGoingAway close), and waits for both copies to exit.
func pipeWebSocket(wsConn, daemon io.ReadWriter, tc *trackedConn) {
	done := make(chan struct{}, 2)
	cp := func(dst io.Writer, src io.Reader) {
		_, _ = io.Copy(dst, src)
		done <- struct{}{}
	}
	go cp(wsConn, daemon)
	go cp(daemon, wsConn)
	<-done
	tc.finishNormal()
	<-done
}

// Serve runs the gateway on ln until it or the gateway closes.
func (g *Gateway) Serve(ln net.Listener) error {
	srv := &http.Server{
		Handler:           g,
		ReadHeaderTimeout: 10 * time.Second,
		IdleTimeout:       60 * time.Second,
	}
	g.mu.Lock()
	if g.closed {
		g.mu.Unlock()
		_ = ln.Close()
		return nil
	}
	if g.servers == nil {
		g.servers = map[net.Listener]*http.Server{}
	}
	g.servers[ln] = srv
	g.mu.Unlock()
	defer func() {
		g.mu.Lock()
		delete(g.servers, ln)
		g.mu.Unlock()
	}()
	err := srv.Serve(ln)
	if errors.Is(err, http.ErrServerClosed) || errors.Is(err, net.ErrClosed) {
		return nil
	}
	return err
}
