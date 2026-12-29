package gateway

import (
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"testing/fstest"
	"time"

	"github.com/coder/websocket"

	"github.com/nklmilojevic/thurm/tailnet/internal/admit"
	"github.com/nklmilojevic/thurm/tailnet/internal/web"
)

const (
	testShareA = "AbCdEf0123456789_-abcd"
	testShareB = "ZyXwVu9876543210_-zyxw"
)

func testWebFS() fstest.MapFS {
	return fstest.MapFS{
		"index.html":    {Data: []byte("<!doctype html><html><body>thurm-web</body></html>")},
		"assets/app.js": {Data: []byte("console.log('thurm');")},
	}
}

func readIngressPreamble(t *testing.T, daemon net.Conn) map[string]any {
	t.Helper()
	var head [8]byte
	if _, err := io.ReadFull(daemon, head[:]); err != nil {
		t.Fatalf("read ingress header: %v", err)
	}
	if binary.LittleEndian.Uint32(head[:4]) != 0xFFFFFFFF {
		t.Fatalf("missing ingress magic: %x", head[:4])
	}
	body := make([]byte, binary.LittleEndian.Uint32(head[4:]))
	if _, err := io.ReadFull(daemon, body); err != nil {
		t.Fatalf("read ingress body: %v", err)
	}
	var p map[string]any
	if err := json.Unmarshal(body, &p); err != nil {
		t.Fatalf("unmarshal ingress preamble: %v", err)
	}
	return p
}

func TestShareUnidentifiedAndFunnelRejectedWithoutDial(t *testing.T) {
	d := newFakeDaemon(t)
	var dials atomic.Int32
	g := &Gateway{
		Via:      "node",
		Identify: func(*http.Request) (admit.Caller, error) { return admit.Caller{}, errors.New("funnel or unknown peer") },
		Policy:   func() admit.Policy { return admit.Policy{OwnerID: 7, AllowFlag: "allow"} },
		Dial: func(ctx context.Context) (net.Conn, error) {
			dials.Add(1)
			return d.dial(ctx)
		},
		Logf: t.Logf,
	}
	srv := httptest.NewServer(g)
	defer srv.Close()
	origin := "http://" + srv.Listener.Addr().String()
	g.SetBrowser(origin, web.Handler(testWebFS(), origin))
	g.SetShares([]string{testShareA})

	for _, tc := range []struct {
		path   string
		cookie *http.Cookie
	}{
		{path: "/"},
		{path: "/s/" + testShareA},
		{path: "/assets/app.js", cookie: &http.Cookie{Name: shareCookieName, Value: testShareA}},
	} {
		req, _ := http.NewRequest(http.MethodGet, srv.URL+tc.path, nil)
		if tc.cookie != nil {
			req.AddCookie(tc.cookie)
		}
		resp, err := http.DefaultClient.Do(req)
		if err != nil {
			t.Fatalf("GET %s: %v", tc.path, err)
		}
		resp.Body.Close()
		if resp.StatusCode != http.StatusForbidden {
			t.Fatalf("GET %s status = %d, want 403", tc.path, resp.StatusCode)
		}
	}

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	_, resp, err := websocket.Dial(ctx, wsURL(srv, ConnectPath+"?share_id="+testShareA), &websocket.DialOptions{
		HTTPHeader: http.Header{"Origin": {origin}},
	})
	if err == nil {
		t.Fatal("unidentified WS dial succeeded")
	}
	if resp == nil || resp.StatusCode != http.StatusForbidden {
		t.Fatalf("unidentified WS status = %v (err=%v), want 403", resp, err)
	}
	if dials.Load() != 0 {
		t.Fatalf("unidentified caller dialed daemon %d times", dials.Load())
	}
}

func TestShareNonOwnerRejectsMissingMalformedAndInactiveShares(t *testing.T) {
	d := newFakeDaemon(t)
	var dials atomic.Int32
	g := &Gateway{
		Via: "node",
		Identify: func(*http.Request) (admit.Caller, error) {
			return admit.Caller{UserID: 99, LoginName: "guest@example.com"}, nil
		},
		Policy: func() admit.Policy { return admit.Policy{OwnerID: 7, AllowFlag: "allow"} },
		Dial: func(ctx context.Context) (net.Conn, error) {
			dials.Add(1)
			return d.dial(ctx)
		},
		Logf: t.Logf,
	}
	srv := httptest.NewServer(g)
	defer srv.Close()
	origin := "http://" + srv.Listener.Addr().String()
	g.SetBrowser(origin, web.Handler(testWebFS(), origin))
	g.SetShares([]string{testShareA})

	for _, tc := range []struct {
		name   string
		path   string
		cookie *http.Cookie
	}{
		{name: "root without share", path: "/"},
		{name: "root even with active share cookie", path: "/", cookie: &http.Cookie{Name: shareCookieName, Value: testShareA}},
		{name: "malformed short share", path: "/s/bad"},
		{name: "empty share", path: "/s/"},
		{name: "extra path segment", path: "/s/" + testShareA + "/extra"},
		{name: "inactive valid-shape share", path: "/s/" + testShareB},
		{name: "assets without cookie", path: "/assets/app.js"},
		{name: "assets with inactive cookie", path: "/assets/app.js", cookie: &http.Cookie{Name: shareCookieName, Value: testShareB}},
		{name: "assets with malformed cookie", path: "/assets/app.js", cookie: &http.Cookie{Name: shareCookieName, Value: "bad"}},
	} {
		req, _ := http.NewRequest(http.MethodGet, srv.URL+tc.path, nil)
		if tc.cookie != nil {
			req.AddCookie(tc.cookie)
		}
		resp, err := http.DefaultClient.Do(req)
		if err != nil {
			t.Fatalf("%s: %v", tc.name, err)
		}
		resp.Body.Close()
		if resp.StatusCode != http.StatusForbidden {
			t.Fatalf("%s: status = %d, want 403", tc.name, resp.StatusCode)
		}
	}

	// Direct ServeHTTP path-traversal probe under /assets/.. must be rejected.
	travReq := httptest.NewRequest(http.MethodGet, "/assets/../index.html", nil)
	travReq.Host = srv.Listener.Addr().String()
	travReq.AddCookie(&http.Cookie{Name: shareCookieName, Value: testShareA})
	travRec := httptest.NewRecorder()
	g.ServeHTTP(travRec, travReq)
	if travRec.Code != http.StatusForbidden {
		t.Fatalf("path traversal under /assets/ got status %d, want 403", travRec.Code)
	}

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	for _, query := range []string{
		"",
		"?share_id=",
		"?share_id=bad",
		"?share_id=" + testShareB,
		"?share_id=" + testShareA + "&share_id=" + testShareA,
	} {
		_, resp, err := websocket.Dial(ctx, wsURL(srv, ConnectPath+query), &websocket.DialOptions{
			HTTPHeader: http.Header{"Origin": {origin}},
		})
		if err == nil {
			t.Fatalf("WS %s succeeded unexpectedly", query)
		}
		if resp == nil || resp.StatusCode != http.StatusForbidden {
			t.Fatalf("WS %s status = %v (err=%v), want 403", query, resp, err)
		}
	}

	// Bad Host / bad Origin on active share must fail 403 without dialing.
	badHostReq := httptest.NewRequest(http.MethodGet, "/s/"+testShareA, nil)
	badHostReq.Host = "evil.example.com"
	badHostRec := httptest.NewRecorder()
	g.ServeHTTP(badHostRec, badHostReq)
	if badHostRec.Code != http.StatusForbidden {
		t.Fatalf("bad host on /s/ status = %d, want 403", badHostRec.Code)
	}

	_, badOrigResp, err := websocket.Dial(ctx, wsURL(srv, ConnectPath+"?share_id="+testShareA), &websocket.DialOptions{
		HTTPHeader: http.Header{"Origin": {"https://evil.example.com"}},
	})
	if err == nil || badOrigResp == nil || badOrigResp.StatusCode != http.StatusForbidden {
		t.Fatalf("bad origin WS = %v (err=%v), want 403", badOrigResp, err)
	}
	if dials.Load() != 0 {
		t.Fatalf("refused callers dialed daemon %d times", dials.Load())
	}
}

func TestShareActiveServesIndexCookieAssetsAndIngressPreamble(t *testing.T) {
	d := newFakeDaemon(t)
	g := &Gateway{
		Via: "node",
		Identify: func(*http.Request) (admit.Caller, error) {
			return admit.Caller{UserID: 99, LoginName: "guest@example.com", Node: "guest-laptop"}, nil
		},
		Policy: func() admit.Policy { return admit.Policy{OwnerID: 7, AllowFlag: "allow"} },
		Dial:   d.dial,
		Logf:   t.Logf,
	}
	srv := httptest.NewServer(g)
	defer srv.Close()
	origin := "http://" + srv.Listener.Addr().String()
	g.SetBrowser(origin, web.Handler(testWebFS(), origin))
	g.SetShares([]string{testShareA})

	// 1. GET /s/<id> serves index.html via web.Handler rewrite, sets HttpOnly SameSite=Strict cookie and no-store.
	resp, err := http.Get(srv.URL + "/s/" + testShareA)
	if err != nil {
		t.Fatal(err)
	}
	body, _ := io.ReadAll(resp.Body)
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET /s/ status = %d, want 200", resp.StatusCode)
	}
	if !strings.Contains(string(body), "thurm-web") {
		t.Fatalf("unexpected /s/ body: %q", body)
	}
	if got := resp.Header.Get("Cache-Control"); got != "no-store" {
		t.Fatalf("Cache-Control = %q, want no-store", got)
	}
	var shareCookie *http.Cookie
	for _, c := range resp.Cookies() {
		if c.Name == shareCookieName {
			shareCookie = c
		}
	}
	if shareCookie == nil || shareCookie.Value != testShareA || !shareCookie.HttpOnly || shareCookie.SameSite != http.SameSiteStrictMode || shareCookie.Path != "/" || shareCookie.Secure {
		t.Fatalf("unexpected HTTP share cookie: %+v", shareCookie)
	}

	// POST /s/<id> is rejected 405 without setting the share cookie.
	postResp, err := http.Post(srv.URL+"/s/"+testShareA, "text/plain", nil)
	if err != nil {
		t.Fatal(err)
	}
	postResp.Body.Close()
	if postResp.StatusCode != http.StatusMethodNotAllowed {
		t.Fatalf("POST /s/ status = %d, want 405", postResp.StatusCode)
	}
	if len(postResp.Cookies()) != 0 {
		t.Fatalf("POST /s/ unexpectedly set cookies: %+v", postResp.Cookies())
	}

	// 2. GET /assets/* with the share cookie succeeds.
	assetReq, _ := http.NewRequest(http.MethodGet, srv.URL+"/assets/app.js", nil)
	assetReq.AddCookie(shareCookie)
	assetResp, err := http.DefaultClient.Do(assetReq)
	if err != nil {
		t.Fatal(err)
	}
	assetBody, _ := io.ReadAll(assetResp.Body)
	assetResp.Body.Close()
	if assetResp.StatusCode != http.StatusOK || string(assetBody) != "console.log('thurm');" {
		t.Fatalf("GET /assets/app.js = (%d, %q)", assetResp.StatusCode, assetBody)
	}

	// 3. HTTPS origin sets Secure flag on cookie and performs canonical host redirect on non-canonical Host.
	httpsOrigin := "https://thurm.tail1234.ts.net"
	g.SetBrowser(httpsOrigin, web.Handler(testWebFS(), httpsOrigin))

	canonRec := httptest.NewRecorder()
	canonReq := httptest.NewRequest(http.MethodGet, "/s/"+testShareA, nil)
	canonReq.Host = "thurm.tail1234.ts.net."
	g.ServeHTTP(canonRec, canonReq)
	if canonRec.Code != http.StatusPermanentRedirect {
		t.Fatalf("non-canonical host redirect status = %d, want 308", canonRec.Code)
	}
	if loc := canonRec.Header().Get("Location"); loc != httpsOrigin+"/s/"+testShareA {
		t.Fatalf("redirect Location = %q", loc)
	}
	if len(canonRec.Result().Cookies()) != 0 {
		t.Fatalf("redirect should not set cookie before canonical host")
	}

	httpsRec := httptest.NewRecorder()
	httpsReq := httptest.NewRequest(http.MethodGet, "/s/"+testShareA, nil)
	httpsReq.Host = "thurm.tail1234.ts.net"
	g.ServeHTTP(httpsRec, httpsReq)
	if httpsRec.Code != http.StatusOK {
		t.Fatalf("HTTPS /s/ status = %d, want 200", httpsRec.Code)
	}
	var secureCookie *http.Cookie
	for _, c := range httpsRec.Result().Cookies() {
		if c.Name == shareCookieName {
			secureCookie = c
		}
	}
	if secureCookie == nil || !secureCookie.Secure || !secureCookie.HttpOnly || secureCookie.SameSite != http.SameSiteStrictMode {
		t.Fatalf("expected Secure HttpOnly SameSite=Strict cookie on HTTPS, got %+v", secureCookie)
	}

	// 4. WebSocket /v1/connect?share_id=<id> forwards share_id in ingress preamble and forces is_owner false.
	g.SetBrowser(origin, web.Handler(testWebFS(), origin))
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	ws, _, err := websocket.Dial(ctx, wsURL(srv, ConnectPath+"?share_id="+testShareA), &websocket.DialOptions{
		HTTPHeader: http.Header{"Origin": {origin}},
	})
	if err != nil {
		t.Fatalf("share WS dial failed: %v", err)
	}
	defer ws.CloseNow()
	daemon := <-d.conns
	defer daemon.Close()
	preamble := readIngressPreamble(t, daemon)
	if preamble["share_id"] != testShareA {
		t.Fatalf("ingress share_id = %v, want %q", preamble["share_id"], testShareA)
	}
	if v, ok := preamble["is_owner"]; ok && v != false {
		t.Fatalf("share ingress claimed is_owner=%v", v)
	}
	if preamble["login_name"] != "guest@example.com" {
		t.Fatalf("ingress login_name = %v", preamble["login_name"])
	}
}

func TestShareMidHandshakeRevocationFailsTrackEntry(t *testing.T) {
	d := newFakeDaemon(t)
	dialing := make(chan struct{})
	release := make(chan struct{})
	g := &Gateway{
		Via: "node",
		Identify: func(*http.Request) (admit.Caller, error) {
			return admit.Caller{UserID: 99, LoginName: "guest@example.com"}, nil
		},
		Policy: func() admit.Policy { return admit.Policy{OwnerID: 7, AllowFlag: "allow"} },
		Dial: func(ctx context.Context) (net.Conn, error) {
			close(dialing)
			<-release
			return d.dial(ctx)
		},
		Logf: t.Logf,
	}
	srv := httptest.NewServer(g)
	defer srv.Close()
	origin := "http://" + srv.Listener.Addr().String()
	g.SetBrowser(origin, web.Handler(testWebFS(), origin))
	g.SetShares([]string{testShareA})

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	type dialRes struct {
		ws  *websocket.Conn
		err error
	}
	done := make(chan dialRes, 1)
	go func() {
		ws, _, err := websocket.Dial(ctx, wsURL(srv, ConnectPath+"?share_id="+testShareA), &websocket.DialOptions{
			HTTPHeader: http.Header{"Origin": {origin}},
		})
		done <- dialRes{ws, err}
	}()
	<-dialing
	// Revoke share while Dial is in flight.
	g.SetShares(nil)
	close(release)

	res := <-done
	if res.err == nil {
		defer res.ws.CloseNow()
		if _, _, err := res.ws.Read(ctx); websocket.CloseStatus(err) != websocket.StatusGoingAway {
			t.Fatalf("mid-handshake revoked share stayed open: %v", err)
		}
	}
	g.mu.Lock()
	tracked := len(g.conns)
	g.mu.Unlock()
	if tracked != 0 {
		t.Fatalf("tracked conns = %d, want 0", tracked)
	}
}

func TestShareRejectedWhenWebIsOffAndCloseShareDropsOnlyMatching(t *testing.T) {
	d := newFakeDaemon(t)
	var dials atomic.Int32
	g := &Gateway{
		Via: "node",
		Identify: func(r *http.Request) (admit.Caller, error) {
			if r.Header.Get("X-Test-User") == "owner" {
				return admit.Caller{UserID: 7, LoginName: "owner@example.com"}, nil
			}
			return admit.Caller{UserID: 99, LoginName: "guest@example.com"}, nil
		},
		Policy: func() admit.Policy { return admit.Policy{OwnerID: 7, AllowFlag: "allow"} },
		Dial: func(ctx context.Context) (net.Conn, error) {
			dials.Add(1)
			return d.dial(ctx)
		},
		Logf: t.Logf,
	}
	srv := httptest.NewServer(g)
	defer srv.Close()
	origin := "http://" + srv.Listener.Addr().String()
	g.SetBrowser(origin, web.Handler(testWebFS(), origin))
	g.SetShares([]string{testShareA, testShareB})

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	// Connect: 2 WebSockets on share A, 1 on share B, and 1 native owner WS.
	dialShare := func(id string) (*websocket.Conn, net.Conn) {
		ws, _, err := websocket.Dial(ctx, wsURL(srv, ConnectPath+"?share_id="+id), &websocket.DialOptions{
			HTTPHeader: http.Header{"Origin": {origin}},
		})
		if err != nil {
			t.Fatalf("dial share %s: %v", id, err)
		}
		dc := <-d.conns
		_ = readIngressPreamble(t, dc)
		return ws, dc
	}

	wsA1, dcA1 := dialShare(testShareA)
	defer wsA1.CloseNow()
	defer dcA1.Close()

	wsA2, dcA2 := dialShare(testShareA)
	defer wsA2.CloseNow()
	defer dcA2.Close()

	wsB, dcB := dialShare(testShareB)
	defer wsB.CloseNow()
	defer dcB.Close()

	ownerWS, _, err := websocket.Dial(ctx, wsURL(srv, ConnectPath), &websocket.DialOptions{
		HTTPHeader: http.Header{"X-Test-User": {"owner"}},
	})
	if err != nil {
		t.Fatalf("owner dial: %v", err)
	}
	defer ownerWS.CloseNow()
	ownerDaemon := <-d.conns
	defer ownerDaemon.Close()
	_ = readIngressPreamble(t, ownerDaemon)

	// Removing share A via SetShares closes only share A WebSockets via CloseShare.
	g.SetShares([]string{testShareB})

	for idx, ws := range []*websocket.Conn{wsA1, wsA2} {
		if _, _, err := ws.Read(ctx); websocket.CloseStatus(err) != websocket.StatusGoingAway {
			t.Fatalf("share A[%d] read err = %v, want StatusGoingAway", idx, err)
		}
	}

	// Share B and owner must stay fully functional.
	if err := wsB.Write(ctx, websocket.MessageBinary, []byte("b-ok")); err != nil {
		t.Fatalf("share B write failed: %v", err)
	}
	bufB := make([]byte, 4)
	if _, err := io.ReadFull(dcB, bufB); err != nil || string(bufB) != "b-ok" {
		t.Fatalf("share B daemon read = %q (%v)", bufB, err)
	}

	if err := ownerWS.Write(ctx, websocket.MessageBinary, []byte("owner-ok")); err != nil {
		t.Fatalf("owner write failed: %v", err)
	}
	bufOwner := make([]byte, 8)
	if _, err := io.ReadFull(ownerDaemon, bufOwner); err != nil || string(bufOwner) != "owner-ok" {
		t.Fatalf("owner daemon read = %q (%v)", bufOwner, err)
	}

	// Turning web off closes remaining share B browser WS, returns 404 on /s/*, and 403 on share WS.
	g.SetBrowser(origin, nil)
	g.CloseBrowsers("browser client turned off")

	if _, _, err := wsB.Read(ctx); websocket.CloseStatus(err) != websocket.StatusGoingAway {
		t.Fatalf("share B read after web off = %v, want StatusGoingAway", err)
	}

	// Owner native WS survives CloseBrowsers.
	if err := ownerWS.Write(ctx, websocket.MessageBinary, []byte("still-here")); err != nil {
		t.Fatalf("owner write after web off failed: %v", err)
	}
	bufOwner2 := make([]byte, 10)
	if _, err := io.ReadFull(ownerDaemon, bufOwner2); err != nil || string(bufOwner2) != "still-here" {
		t.Fatalf("owner daemon read after web off = %q (%v)", bufOwner2, err)
	}

	beforeDials := dials.Load()
	httpResp, err := http.Get(srv.URL + "/s/" + testShareB)
	if err != nil {
		t.Fatal(err)
	}
	httpResp.Body.Close()
	if httpResp.StatusCode != http.StatusNotFound {
		t.Fatalf("/s/ with web=nil status = %d, want 404", httpResp.StatusCode)
	}

	_, wsResp, err := websocket.Dial(ctx, wsURL(srv, ConnectPath+"?share_id="+testShareB), &websocket.DialOptions{
		HTTPHeader: http.Header{"Origin": {origin}},
	})
	if err == nil || wsResp == nil || wsResp.StatusCode != http.StatusForbidden {
		t.Fatalf("share WS with web=nil = %v (err=%v), want 403", wsResp, err)
	}
	if dials.Load() != beforeDials {
		t.Fatalf("rejected share WS with web=nil dialed daemon (%d -> %d)", beforeDials, dials.Load())
	}
}
