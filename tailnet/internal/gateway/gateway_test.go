package gateway

import (
	"bufio"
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
	"time"

	"github.com/coder/websocket"

	"github.com/nklmilojevic/thurm/tailnet/internal/admit"
)

// fakeDaemon is a buffered socket, like the daemon's, handing each accepted connection to the
// test.
type fakeDaemon struct {
	ln    net.Listener
	conns chan net.Conn
}

func newFakeDaemon(t *testing.T) *fakeDaemon {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	d := &fakeDaemon{ln: ln, conns: make(chan net.Conn, 4)}
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			d.conns <- c
		}
	}()
	t.Cleanup(func() { ln.Close() })
	return d
}

func (d *fakeDaemon) dial(ctx context.Context) (net.Conn, error) {
	var dialer net.Dialer
	return dialer.DialContext(ctx, "tcp", d.ln.Addr().String())
}

func newGateway(t *testing.T, caller admit.Caller) (*httptest.Server, *fakeDaemon) {
	t.Helper()
	d := newFakeDaemon(t)
	g := &Gateway{
		Via:      "node",
		Identify: func(*http.Request) (admit.Caller, error) { return caller, nil },
		Policy:   func() admit.Policy { return admit.Policy{OwnerID: 7, AllowFlag: "allow"} },
		Dial:     d.dial,
		Logf:     t.Logf,
	}
	srv := httptest.NewServer(g)
	t.Cleanup(srv.Close)
	return srv, d
}

func wsURL(srv *httptest.Server, path string) string {
	return "ws" + strings.TrimPrefix(srv.URL, "http") + path
}

func TestProxiesTheOwnerWithIngress(t *testing.T) {
	srv, d := newGateway(t, admit.Caller{UserID: 7, LoginName: "me@example.com", Node: "phone"})
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	ws, _, err := websocket.Dial(ctx, wsURL(srv, ConnectPath), nil)
	if err != nil {
		t.Fatal(err)
	}
	defer ws.CloseNow()
	daemon := <-d.conns
	r := bufio.NewReader(daemon)

	var head [8]byte
	if _, err := io.ReadFull(r, head[:]); err != nil {
		t.Fatal(err)
	}
	if binary.LittleEndian.Uint32(head[:4]) != 0xFFFFFFFF {
		t.Fatalf("no ingress magic: %x", head)
	}
	body := make([]byte, binary.LittleEndian.Uint32(head[4:]))
	if _, err := io.ReadFull(r, body); err != nil {
		t.Fatal(err)
	}
	var p map[string]any
	if err := json.Unmarshal(body, &p); err != nil || p["login_name"] != "me@example.com" || p["is_owner"] != true {
		t.Fatalf("principal %s (%v)", body, err)
	}

	// Client bytes reach the daemon after the preamble, and the daemon's come back.
	if err := ws.Write(ctx, websocket.MessageBinary, []byte("hello")); err != nil {
		t.Fatal(err)
	}
	got := make([]byte, 5)
	if _, err := io.ReadFull(r, got); err != nil || string(got) != "hello" {
		t.Fatalf("daemon got %q (%v)", got, err)
	}
	go daemon.Write([]byte("world"))
	_, msg, err := ws.Read(ctx)
	if err != nil || string(msg) != "world" {
		t.Fatalf("client got %q (%v)", msg, err)
	}
}

func TestRefusesAnotherUser(t *testing.T) {
	srv, d := newGateway(t, admit.Caller{UserID: 8, LoginName: "you@example.com"})
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	_, resp, err := websocket.Dial(ctx, wsURL(srv, ConnectPath), nil)
	if err == nil {
		t.Fatal("upgrade succeeded")
	}
	if resp == nil || resp.StatusCode != http.StatusForbidden {
		t.Fatalf("response %v, err %v", resp, err)
	}
	select {
	case <-d.conns:
		t.Fatal("refused caller reached the daemon")
	case <-time.After(100 * time.Millisecond):
	}
}

func TestOtherPathsAre404(t *testing.T) {
	srv, _ := newGateway(t, admit.Caller{UserID: 7})
	resp, err := http.Get(srv.URL + "/")
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusNotFound {
		t.Fatalf("status %d", resp.StatusCode)
	}
}

func TestUnidentifiedIsForbidden(t *testing.T) {
	d := newFakeDaemon(t)
	g := &Gateway{
		Via:      "host",
		Identify: func(*http.Request) (admit.Caller, error) { return admit.Caller{}, errors.New("no such peer") },
		Policy:   func() admit.Policy { return admit.Policy{AllowAll: true} },
		Dial:     d.dial,
		Logf:     t.Logf,
	}
	srv := httptest.NewServer(g)
	defer srv.Close()
	resp, err := http.Get(srv.URL + ConnectPath)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("status %d", resp.StatusCode)
	}
}

func TestCloseAllDropsACallerStillBeingAdmitted(t *testing.T) {
	d := newFakeDaemon(t)
	dialing := make(chan struct{})
	release := make(chan struct{})
	g := &Gateway{
		Via:      "node",
		Identify: func(*http.Request) (admit.Caller, error) { return admit.Caller{UserID: 7}, nil },
		Policy:   func() admit.Policy { return admit.Policy{OwnerID: 7, AllowFlag: "allow"} },
		Dial: func(ctx context.Context) (net.Conn, error) {
			close(dialing)
			<-release
			return d.dial(ctx)
		},
		Logf: t.Logf,
	}
	srv := httptest.NewServer(g)
	t.Cleanup(srv.Close)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	type result struct {
		ws  *websocket.Conn
		err error
	}
	done := make(chan result, 1)
	go func() {
		ws, _, err := websocket.Dial(ctx, wsURL(srv, ConnectPath), nil)
		done <- result{ws, err}
	}()
	<-dialing
	// Admitted, still dialing the daemon: serving is turned off now.
	g.CloseAll("tailscale serving turned off")
	close(release)

	r := <-done
	if r.err == nil {
		defer r.ws.CloseNow()
		_, _, err := r.ws.Read(ctx)
		if websocket.CloseStatus(err) != websocket.StatusGoingAway {
			t.Fatalf("a caller admitted before CloseAll was proxied after it: %v", err)
		}
	}
	g.mu.Lock()
	n := len(g.conns)
	g.mu.Unlock()
	if n != 0 {
		t.Fatalf("%d connections tracked after CloseAll", n)
	}
}

func TestCloseTerminatesKeepAliveConnectionsAndRejectsFurtherRequests(t *testing.T) {
	d := newFakeDaemon(t)
	var dials atomic.Int32
	g := &Gateway{
		Via:      "node",
		Identify: func(*http.Request) (admit.Caller, error) { return admit.Caller{UserID: 7}, nil },
		Policy:   func() admit.Policy { return admit.Policy{OwnerID: 7, AllowFlag: "allow"} },
		Dial: func(ctx context.Context) (net.Conn, error) {
			dials.Add(1)
			return d.dial(ctx)
		},
		Logf: t.Logf,
	}
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	srvDone := make(chan error, 1)
	go func() { srvDone <- g.Serve(ln) }()

	// Open a raw HTTP/1.1 Keep-Alive connection and complete one request.
	conn, err := net.DialTimeout("tcp", ln.Addr().String(), 2*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if _, err := io.WriteString(conn, "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"); err != nil {
		t.Fatal(err)
	}
	br := bufio.NewReader(conn)
	req, _ := http.NewRequest(http.MethodGet, "/", nil)
	resp, err := http.ReadResponse(br, req)
	if err != nil {
		t.Fatal(err)
	}
	io.Copy(io.Discard, resp.Body)
	resp.Body.Close()

	// Closing the gateway must close the tracked http.Server and drop the idle Keep-Alive socket.
	g.Close("tailscale serving turned off")
	select {
	case err := <-srvDone:
		if err != nil {
			t.Fatalf("Serve returned %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("Serve did not exit after Close")
	}

	_ = conn.SetDeadline(time.Now().Add(2 * time.Second))
	_, _ = io.WriteString(conn, "GET "+ConnectPath+" HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n")
	if resp2, err := http.ReadResponse(br, req); err == nil {
		resp2.Body.Close()
		t.Fatalf("Keep-Alive connection was not closed after Close (got status %d)", resp2.StatusCode)
	}
	if dials.Load() != 0 {
		t.Fatalf("closed gateway dialed daemon %d times", dials.Load())
	}

	// Direct ServeHTTP, authorize, and track must reject after Close.
	rec := httptest.NewRecorder()
	directReq := httptest.NewRequest(http.MethodGet, ConnectPath, nil)
	g.ServeHTTP(rec, directReq)
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("ServeHTTP after Close status = %d, want 503", rec.Code)
	}
	rec2 := httptest.NewRecorder()
	if _, _, _, ok := g.authorize(rec2, directReq); ok || rec2.Code != http.StatusServiceUnavailable {
		t.Fatalf("authorize after Close = (%v, %d), want (false, 503)", ok, rec2.Code)
	}
	if g.track(nil, 0, 0, false) {
		t.Fatal("track succeeded after Close")
	}
}

func TestConnectRejectsBrowserOriginWhenWebIsOffWhileNativeStillConnects(t *testing.T) {
	d := newFakeDaemon(t)
	var dials atomic.Int32
	g := &Gateway{
		Via:      "node",
		Identify: func(*http.Request) (admit.Caller, error) { return admit.Caller{UserID: 7}, nil },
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
	// Non-empty Origin is set, but Web is nil (tailscale.web = false).
	g.SetBrowser(origin, nil)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	// Browser with the node's own Origin must still get 403 Forbidden and never dial the daemon.
	_, resp, err := websocket.Dial(ctx, wsURL(srv, ConnectPath), &websocket.DialOptions{
		HTTPHeader: http.Header{"Origin": {origin}},
	})
	if err == nil {
		t.Fatal("browser upgrade succeeded when Web is off")
	}
	if resp == nil || resp.StatusCode != http.StatusForbidden {
		t.Fatalf("browser response = %v, err = %v, want 403", resp, err)
	}
	if dials.Load() != 0 {
		t.Fatalf("rejected browser dialed daemon %d times", dials.Load())
	}

	// Native app (no Origin) still connects cleanly.
	ws, _, err := websocket.Dial(ctx, wsURL(srv, ConnectPath), nil)
	if err != nil {
		t.Fatalf("native app dial failed: %v", err)
	}
	defer ws.CloseNow()
	<-d.conns
	if dials.Load() != 1 {
		t.Fatalf("dials = %d, want 1", dials.Load())
	}
}

func TestCloseBrowsersDropsActiveAndMidHandshakeBrowsersWhileKeepingNativeAlive(t *testing.T) {
	d := newFakeDaemon(t)
	dialing := make(chan struct{}, 1)
	release := make(chan struct{})
	var blockThird atomic.Bool
	g := &Gateway{
		Via:      "node",
		Identify: func(*http.Request) (admit.Caller, error) { return admit.Caller{UserID: 7}, nil },
		Policy:   func() admit.Policy { return admit.Policy{OwnerID: 7, AllowFlag: "allow"} },
		Dial: func(ctx context.Context) (net.Conn, error) {
			if blockThird.Load() {
				select {
				case dialing <- struct{}{}:
				default:
				}
				<-release
			}
			return d.dial(ctx)
		},
		Logf: t.Logf,
	}
	srv := httptest.NewServer(g)
	defer srv.Close()
	origin := "http://" + srv.Listener.Addr().String()
	webHandler := http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = io.WriteString(w, "ok")
	})
	g.SetBrowser(origin, webHandler)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	// 1. Active browser WS.
	browserWS, _, err := websocket.Dial(ctx, wsURL(srv, ConnectPath), &websocket.DialOptions{
		HTTPHeader: http.Header{"Origin": {origin}},
	})
	if err != nil {
		t.Fatal(err)
	}
	defer browserWS.CloseNow()
	<-d.conns

	// 2. Active native WS (no Origin).
	nativeWS, _, err := websocket.Dial(ctx, wsURL(srv, ConnectPath), nil)
	if err != nil {
		t.Fatal(err)
	}
	defer nativeWS.CloseNow()
	nativeDaemon := <-d.conns
	// Drain native ingress preamble.
	var head [8]byte
	if _, err := io.ReadFull(nativeDaemon, head[:]); err != nil {
		t.Fatal(err)
	}
	plen := binary.LittleEndian.Uint32(head[4:])
	if _, err := io.ReadFull(nativeDaemon, make([]byte, plen)); err != nil {
		t.Fatal(err)
	}

	// 3. Mid-handshake browser WS blocked inside Dial.
	blockThird.Store(true)
	type dialRes struct {
		ws  *websocket.Conn
		err error
	}
	midDone := make(chan dialRes, 1)
	go func() {
		ws, _, err := websocket.Dial(ctx, wsURL(srv, ConnectPath), &websocket.DialOptions{
			HTTPHeader: http.Header{"Origin": {origin}},
		})
		midDone <- dialRes{ws, err}
	}()
	<-dialing

	g.SetBrowser(origin, nil)
	g.CloseBrowsers("browser client turned off")
	close(release)

	// Active browser WS must close with StatusGoingAway.
	if _, _, err := browserWS.Read(ctx); websocket.CloseStatus(err) != websocket.StatusGoingAway {
		t.Fatalf("active browser read err = %v, want StatusGoingAway", err)
	}

	// Mid-handshake browser WS must not stay open.
	mr := <-midDone
	if mr.err == nil {
		defer mr.ws.CloseNow()
		if _, _, err := mr.ws.Read(ctx); websocket.CloseStatus(err) != websocket.StatusGoingAway {
			t.Fatalf("mid-handshake browser read err = %v, want StatusGoingAway", err)
		}
	}

	// Native WS must remain fully functional.
	if err := nativeWS.Write(ctx, websocket.MessageBinary, []byte("still-alive")); err != nil {
		t.Fatalf("native write failed after CloseBrowsers: %v", err)
	}
	got := make([]byte, len("still-alive"))
	if _, err := io.ReadFull(nativeDaemon, got); err != nil || string(got) != "still-alive" {
		t.Fatalf("native daemon read = %q (%v)", got, err)
	}
}

func TestCloseListenerClosesOnlyTargetedListenerKeepAliveServer(t *testing.T) {
	d := newFakeDaemon(t)
	g := &Gateway{
		Via:      "node",
		Identify: func(*http.Request) (admit.Caller, error) { return admit.Caller{UserID: 7}, nil },
		Policy:   func() admit.Policy { return admit.Policy{OwnerID: 7, AllowFlag: "allow"} },
		Dial:     d.dial,
		Logf:     t.Logf,
	}
	ln1, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	ln2, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		ln1.Close()
		t.Fatal(err)
	}
	done1 := make(chan error, 1)
	done2 := make(chan error, 1)
	go func() { done1 <- g.Serve(ln1) }()
	go func() { done2 <- g.Serve(ln2) }()
	defer g.Close("done")

	// Open an idle HTTP/1.1 Keep-Alive connection to ln1.
	c1, err := net.DialTimeout("tcp", ln1.Addr().String(), 2*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer c1.Close()
	if _, err := io.WriteString(c1, "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"); err != nil {
		t.Fatal(err)
	}
	br := bufio.NewReader(c1)
	req, _ := http.NewRequest(http.MethodGet, "/", nil)
	resp, err := http.ReadResponse(br, req)
	if err != nil {
		t.Fatal(err)
	}
	io.Copy(io.Discard, resp.Body)
	resp.Body.Close()

	// Close ln1 only; ln2 must continue serving.
	g.CloseListener(ln1)
	select {
	case err := <-done1:
		if err != nil {
			t.Fatalf("ln1 Serve returned %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("ln1 Serve did not stop after CloseListener")
	}
	_ = c1.SetDeadline(time.Now().Add(2 * time.Second))
	_, _ = io.WriteString(c1, "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
	if resp2, err := http.ReadResponse(br, req); err == nil {
		resp2.Body.Close()
		t.Fatalf("ln1 Keep-Alive connection stayed alive (status %d)", resp2.StatusCode)
	}

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	ws, _, err := websocket.Dial(ctx, "ws://"+ln2.Addr().String()+ConnectPath, nil)
	if err != nil {
		t.Fatalf("ln2 stopped working after CloseListener(ln1): %v", err)
	}
	ws.CloseNow()
	<-d.conns

	g.Close("cleanup")
	<-done2
}

func TestWebSocketDeflateRequiresExplicitOptIn(t *testing.T) {
	srv, d := newGateway(t, admit.Caller{UserID: 7, LoginName: "me@example.com", Node: "web"})
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	// 1. Default upgrade keeps permessage-deflate disabled even when client advertises it.
	wsDefault, respDefault, err := websocket.Dial(ctx, wsURL(srv, ConnectPath), &websocket.DialOptions{
		CompressionMode: websocket.CompressionNoContextTakeover,
	})
	if err != nil {
		t.Fatalf("default dial: %v", err)
	}
	if ext := respDefault.Header.Get("Sec-WebSocket-Extensions"); ext != "" {
		t.Fatalf("expected default upgrade without permessage-deflate, got %q", ext)
	}
	wsDefault.CloseNow()
	(<-d.conns).Close()

	// 2. ?ws_deflate=1 enables stateless CompressionNoContextTakeover.
	wsQuery, respQuery, err := websocket.Dial(ctx, wsURL(srv, ConnectPath+"?ws_deflate=1"), &websocket.DialOptions{
		CompressionMode: websocket.CompressionNoContextTakeover,
	})
	if err != nil {
		t.Fatalf("ws_deflate=1 dial: %v", err)
	}
	if ext := respQuery.Header.Get("Sec-WebSocket-Extensions"); !strings.Contains(ext, "permessage-deflate") {
		t.Fatalf("expected permessage-deflate with ?ws_deflate=1, got %q", ext)
	}
	wsQuery.CloseNow()
	(<-d.conns).Close()

	// 3. X-Thurm-WS-Deflate: 1 header also enables CompressionNoContextTakeover.
	wsHeader, respHeader, err := websocket.Dial(ctx, wsURL(srv, ConnectPath), &websocket.DialOptions{
		CompressionMode: websocket.CompressionNoContextTakeover,
		HTTPHeader:      http.Header{"X-Thurm-WS-Deflate": []string{"1"}},
	})
	if err != nil {
		t.Fatalf("X-Thurm-WS-Deflate dial: %v", err)
	}
	if ext := respHeader.Header.Get("Sec-WebSocket-Extensions"); !strings.Contains(ext, "permessage-deflate") {
		t.Fatalf("expected permessage-deflate with X-Thurm-WS-Deflate, got %q", ext)
	}
	wsHeader.CloseNow()
	(<-d.conns).Close()
}

func TestIngressOwnerClaimUnderAllowAll(t *testing.T) {
	readIngress := func(t *testing.T, caller admit.Caller, pol admit.Policy) map[string]any {
		t.Helper()
		d := newFakeDaemon(t)
		g := &Gateway{
			Via:      "node",
			Identify: func(*http.Request) (admit.Caller, error) { return caller, nil },
			Policy:   func() admit.Policy { return pol },
			Dial:     d.dial,
			Logf:     t.Logf,
		}
		srv := httptest.NewServer(g)
		defer srv.Close()

		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		ws, _, err := websocket.Dial(ctx, wsURL(srv, ConnectPath), nil)
		if err != nil {
			t.Fatal(err)
		}
		defer ws.CloseNow()

		daemon := <-d.conns
		defer daemon.Close()
		var head [8]byte
		if _, err := io.ReadFull(daemon, head[:]); err != nil {
			t.Fatal(err)
		}
		body := make([]byte, binary.LittleEndian.Uint32(head[4:]))
		if _, err := io.ReadFull(daemon, body); err != nil {
			t.Fatal(err)
		}
		var p map[string]any
		if err := json.Unmarshal(body, &p); err != nil {
			t.Fatal(err)
		}
		return p
	}

	pol := admit.Policy{OwnerID: 7, AllowAll: true, AllowFlag: "allow"}

	ownerP := readIngress(t, admit.Caller{UserID: 7, LoginName: "owner@example.com"}, pol)
	if ownerP["is_owner"] != true {
		t.Fatalf("expected is_owner=true for owner under AllowAll, got %v", ownerP)
	}

	memberP := readIngress(t, admit.Caller{UserID: 8, LoginName: "member@example.com"}, pol)
	if v, ok := memberP["is_owner"]; ok && v != false {
		t.Fatalf("expected non-owner under AllowAll not to have is_owner=true, got %v", memberP)
	}

	taggedP := readIngress(t, admit.Caller{UserID: 7, Node: "ci", Tags: []string{"tag:ci"}}, pol)
	if v, ok := taggedP["is_owner"]; ok && v != false {
		t.Fatalf("expected tagged caller under AllowAll not to have is_owner=true, got %v", taggedP)
	}
}
