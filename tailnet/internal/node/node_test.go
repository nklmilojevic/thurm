package node

import (
	"bufio"
	"context"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"

	"github.com/coder/websocket"
	"tailscale.com/ipn/ipnstate"
	"tailscale.com/tsnet"

	"github.com/nklmilojevic/thurm/tailnet/internal/admit"
	"github.com/nklmilojevic/thurm/tailnet/internal/gateway"
	"github.com/nklmilojevic/thurm/tailnet/internal/status"
)

// Host-only serving never enables the node; its status must still be one the daemon reads.
func TestNeverEnabledReportsHTTPSUnavailable(t *testing.T) {
	var s status.Status
	(&Node{}).Status(&s)
	if s.State != "off" || s.HTTPS.State != "unavailable" {
		t.Fatalf("got state %q, https %q", s.State, s.HTTPS.State)
	}
}

func TestEnableDisablingWebClosesBrowsersKeepsNativeAndRejectsOrigin(t *testing.T) {
	dln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer dln.Close()
	daemonConns := make(chan net.Conn, 4)
	go func() {
		for {
			c, err := dln.Accept()
			if err != nil {
				return
			}
			daemonConns <- c
		}
	}()

	var dials atomic.Int32
	gw := &gateway.Gateway{
		Via:      "node",
		Identify: func(*http.Request) (admit.Caller, error) { return admit.Caller{UserID: 7}, nil },
		Policy:   func() admit.Policy { return admit.Policy{OwnerID: 7, AllowFlag: AllowFlag} },
		Dial: func(ctx context.Context) (net.Conn, error) {
			dials.Add(1)
			var dialer net.Dialer
			return dialer.DialContext(ctx, "tcp", dln.Addr().String())
		},
		Logf: t.Logf,
	}
	n := &Node{
		srv:   &tsnet.Server{},
		gw:    gw,
		cfg:   Config{Hostname: "thurm", Web: true, AllowMembers: true},
		https: status.HTTPS{State: "ready"},
		st:    &ipnstate.Status{Self: &ipnstate.PeerStatus{UserID: 7, DNSName: "thurm.tail1234.ts.net."}},
		Logf:  t.Logf,
	}
	n.serveBrowser()

	srv := httptest.NewServer(gw)
	defer srv.Close()
	wsURL := "ws://" + srv.Listener.Addr().String() + gateway.ConnectPath
	origin := "https://thurm.tail1234.ts.net"

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	browserWS, _, err := websocket.Dial(ctx, wsURL, &websocket.DialOptions{
		Host:       "thurm.tail1234.ts.net",
		HTTPHeader: http.Header{"Origin": {origin}},
	})
	if err != nil {
		t.Fatalf("initial browser dial failed: %v", err)
	}
	defer browserWS.CloseNow()
	<-daemonConns

	nativeWS, _, err := websocket.Dial(ctx, wsURL, nil)
	if err != nil {
		t.Fatalf("native dial failed: %v", err)
	}
	defer nativeWS.CloseNow()
	nativeDaemon := <-daemonConns
	defer nativeDaemon.Close()
	var head [8]byte
	if _, err := io.ReadFull(nativeDaemon, head[:]); err != nil {
		t.Fatal(err)
	}
	plen := int(uint32(head[4]) | uint32(head[5])<<8 | uint32(head[6])<<16 | uint32(head[7])<<24)
	if _, err := io.ReadFull(nativeDaemon, make([]byte, plen)); err != nil {
		t.Fatal(err)
	}

	// Disable Web via Node.Enable.
	if err := n.Enable(Config{Hostname: "thurm", Web: false, AllowMembers: true}); err != nil {
		t.Fatalf("Node.Enable(Web=false) failed: %v", err)
	}
	if gw.Origin != origin || gw.Web != nil {
		t.Fatalf("got Origin=%q Web=%v, want Origin=%q Web=nil", gw.Origin, gw.Web, origin)
	}

	// Active browser WebSocket must close with StatusGoingAway.
	if _, _, err := browserWS.Read(ctx); websocket.CloseStatus(err) != websocket.StatusGoingAway {
		t.Fatalf("browser WS read err = %v, want StatusGoingAway", err)
	}

	// Subsequent browser connection with the node's own Origin must be rejected (403) without dialing.
	beforeDials := dials.Load()
	_, resp, err := websocket.Dial(ctx, wsURL, &websocket.DialOptions{
		Host:       "thurm.tail1234.ts.net",
		HTTPHeader: http.Header{"Origin": {origin}},
	})
	if err == nil {
		t.Fatal("browser upgrade succeeded after Web=false")
	}
	if resp == nil || resp.StatusCode != http.StatusForbidden {
		t.Fatalf("subsequent browser response = %v, err = %v, want 403", resp, err)
	}
	if dials.Load() != beforeDials {
		t.Fatalf("rejected browser dialed daemon (%d -> %d)", beforeDials, dials.Load())
	}

	// Native WebSocket must stay alive.
	if err := nativeWS.Write(ctx, websocket.MessageBinary, []byte("native-ok")); err != nil {
		t.Fatalf("native WS failed after Web=false: %v", err)
	}
	got := make([]byte, len("native-ok"))
	if _, err := io.ReadFull(nativeDaemon, got); err != nil || string(got) != "native-ok" {
		t.Fatalf("native daemon read = %q (%v)", got, err)
	}
}

func TestBindingTLSClosesPlainListenerAndBlocksLaterPlainServe(t *testing.T) {
	gw := &gateway.Gateway{
		Via:      "node",
		Identify: func(*http.Request) (admit.Caller, error) { return admit.Caller{UserID: 7}, nil },
		Policy:   func() admit.Policy { return admit.Policy{OwnerID: 7, AllowFlag: AllowFlag} },
		Dial: func(context.Context) (net.Conn, error) {
			return nil, context.Canceled
		},
		Logf: t.Logf,
	}
	plainLn, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	tlsLn, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		plainLn.Close()
		t.Fatal(err)
	}
	defer tlsLn.Close()

	n := &Node{Logf: t.Logf, gen: 1, gw: gw}
	n.servePlain(1, plainLn, gw)

	// Open an idle HTTP/1.1 Keep-Alive connection to the plain listener.
	conn, err := net.DialTimeout("tcp", plainLn.Addr().String(), 2*time.Second)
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

	// Binding TLS :443 must atomically clear n.plainLn, close plainLn, and drop idle Keep-Alive connections.
	if !n.installTLSListener(1, tlsLn, gw) {
		t.Fatal("installTLSListener returned false")
	}
	n.mu.Lock()
	plainCleared := n.plainLn == nil && n.ln == tlsLn
	n.mu.Unlock()
	if !plainCleared {
		t.Fatal("plainLn was not cleared or ln was not installed")
	}

	_ = conn.SetDeadline(time.Now().Add(2 * time.Second))
	_, _ = io.WriteString(conn, "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
	if resp2, err := http.ReadResponse(br, req); err == nil {
		resp2.Body.Close()
		t.Fatalf("plain Keep-Alive connection survived TLS bind (status %d)", resp2.StatusCode)
	}

	// A racing servePlain after TLS bound must close its listener immediately and never install n.plainLn.
	latePlainLn, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	n.servePlain(1, latePlainLn, gw)
	n.mu.Lock()
	stillNil := n.plainLn == nil
	n.mu.Unlock()
	if !stillNil {
		t.Fatal("servePlain installed plainLn after TLS bound")
	}
	if _, err := net.DialTimeout("tcp", latePlainLn.Addr().String(), 500*time.Millisecond); err == nil {
		t.Fatal("late plain listener was not closed immediately")
	}
}

func TestTSNetDiagLogFilterAndRateLimit(t *testing.T) {
	wantLogged := []string{
		"magicsock: home is now derp-4 (fra)",
		"magicsock: derp-10 connected; connGen=2",
		"netcheck: report: udp=true preferredDERP=4",
		"derphttp.Client.Recv: connecting to derp-12",
		"magicsock: endpoints changed: 10.0.0.1:41641",
		"health(warnable=dns-os-config): getting OS base config",
	}
	for _, msg := range wantLogged {
		if !shouldLogTSNetDiag(msg) {
			t.Errorf("expected diagnostic line to be logged: %q", msg)
		}
	}

	wantDropped := []string{
		"controlclient: map response tick",
		"wgengine: idle keepalive",
		"dns: resolved example.com",
	}
	for _, msg := range wantDropped {
		if shouldLogTSNetDiag(msg) {
			t.Errorf("expected routine line to be filtered out: %q", msg)
		}
	}

	var lim tsnetDiagLimiter
	base := time.Unix(1_700_000_000, 0)
	for i := 0; i < 10; i++ {
		if !lim.allow(base) {
			t.Fatalf("burst entry %d should be allowed", i)
		}
	}
	if lim.allow(base) {
		t.Fatal("11th entry in same instant should be rate-limited")
	}
	if !lim.allow(base.Add(time.Second)) {
		t.Fatal("entry after 1s refill should be allowed")
	}

	var got []string
	n := &Node{
		Logf: func(format string, args ...any) {
			got = append(got, fmt.Sprintf(format, args...))
		},
	}
	n.diagLogf("routine chatter %d", 1)
	n.diagLogf("magicsock: home is now derp-%d\n", 4)
	if len(got) != 1 || got[0] != "tsnet: magicsock: home is now derp-4" {
		t.Fatalf("unexpected logged lines: %v", got)
	}
}
