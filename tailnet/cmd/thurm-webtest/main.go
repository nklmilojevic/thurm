// Command thurm-webtest serves the browser client over plain HTTP for end-to-end tests. It is a
// development harness and is never shipped: it stands in for the node's HTTPS listener, admitting
// one fixed owner and proxying /v1/connect to a thurmd socket the test starts.
//
//	thurm-webtest --socket PATH --dist DIR [--listen 127.0.0.1:0] [--guest] [--guest-listen ADDR]
//
// Once listening it prints "listening on http://HOST:PORT" to stdout (and
// "guest listening on http://HOST:PORT" when --guest-listen is set).
package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"errors"
	"flag"
	"fmt"
	"io"
	"io/fs"
	"log"
	"net"
	"net/http"
	"os"
	"slices"
	"strings"
	"sync"
	"time"

	"github.com/nklmilojevic/thurm/tailnet/internal/admit"
	"github.com/nklmilojevic/thurm/tailnet/internal/gateway"
	"github.com/nklmilojevic/thurm/tailnet/internal/web"
)

const (
	ownerID = int64(1)
	guestID = int64(2)

	protocolVersion = uint64(18)
	reqHello        = uint64(0)
	reqListShares   = uint64(127)
	respHello       = uint64(1)
	respShares      = uint64(52)
)

func main() {
	listen := flag.String("listen", "127.0.0.1:0", "the address to listen on")
	guestListen := flag.String("guest-listen", "", "optional second address admitting a non-owner guest caller")
	guest := flag.Bool("guest", false, "identify callers on the primary listener as a non-owner guest")
	socket := flag.String("socket", "", "the thurmd socket to proxy to")
	dist := flag.String("dist", "", "serve the web client from this directory, not the embedded bundle")
	irohOriginsFlag := flag.String("iroh-connect-origins", "", "comma-separated explicit Iroh relay/discovery origins for CSP connect-src")
	flag.Parse()
	log.SetFlags(0)
	log.SetPrefix("thurm-webtest: ")
	if *socket == "" || *dist == "" {
		log.Fatal("usage: thurm-webtest --socket PATH --dist DIR [--listen ADDR] [--guest] [--guest-listen ADDR] [--iroh-connect-origins ORIGINS]")
	}
	var irohOrigins []string
	if strings.TrimSpace(*irohOriginsFlag) != "" {
		irohOrigins = strings.Split(*irohOriginsFlag, ",")
	}

	ln, err := net.Listen("tcp", *listen)
	if err != nil {
		log.Fatal(err)
	}
	origin := "http://" + ln.Addr().String()
	distFS := os.DirFS(*dist)

	primaryCaller := ownerCaller()
	if *guest {
		primaryCaller = guestCaller()
	}
	gw := newGateway(*socket, origin, distFS, primaryCaller, irohOrigins)
	gws := []*gateway.Gateway{gw}

	var guestLn net.Listener
	var guestGW *gateway.Gateway
	var guestOrigin string
	if *guestListen != "" {
		guestLn, err = net.Listen("tcp", *guestListen)
		if err != nil {
			log.Fatal(err)
		}
		guestOrigin = "http://" + guestLn.Addr().String()
		guestGW = newGateway(*socket, guestOrigin, distFS, guestCaller(), irohOrigins)
		gws = append(gws, guestGW)
	}

	syncer := newShareSyncer(*socket, gws)
	if ids, err := syncer.syncOnce(); err == nil {
		syncer.apply(ids)
	}
	go syncer.loop()

	fmt.Printf("listening on %s\n", origin)
	if guestLn != nil {
		fmt.Printf("guest listening on %s\n", guestOrigin)
		go func() {
			if err := serveWithSync(guestLn, guestGW, syncer); err != nil {
				log.Fatal(err)
			}
		}()
	}
	if err := serveWithSync(ln, gw, syncer); err != nil {
		log.Fatal(err)
	}
}

func ownerCaller() admit.Caller {
	return admit.Caller{UserID: ownerID, LoginName: "test@example", Node: "webtest"}
}

func guestCaller() admit.Caller {
	return admit.Caller{UserID: guestID, LoginName: "guest@example", Node: "webtest-guest"}
}

func newGateway(socket, origin string, distFS fs.FS, caller admit.Caller, irohOrigins []string) *gateway.Gateway {
	gw := &gateway.Gateway{
		Via: "webtest",
		Identify: func(*http.Request) (admit.Caller, error) {
			return caller, nil
		},
		Policy: func() admit.Policy {
			return admit.Policy{OwnerID: ownerID, AllowFlag: "webtest"}
		},
		Dial: func(ctx context.Context) (net.Conn, error) {
			var d net.Dialer
			return d.DialContext(ctx, "unix", socket)
		},
		Logf: log.Printf,
	}
	gw.SetBrowser(origin, web.HandlerWithOptions(distFS, origin, web.Options{
		IrohConnectOrigins: irohOrigins,
	}))
	return gw
}

func serveWithSync(ln net.Listener, gw *gateway.Gateway, syncer *shareSyncer) error {
	h := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.HasPrefix(r.URL.Path, "/s/") || (r.URL.Path == gateway.ConnectPath && r.URL.Query().Has("share_id")) {
			syncer.syncAndApply()
		}
		gw.ServeHTTP(w, r)
	})
	srv := &http.Server{
		Handler:           h,
		ReadHeaderTimeout: 10 * time.Second,
		IdleTimeout:       60 * time.Second,
	}
	err := srv.Serve(ln)
	if errors.Is(err, http.ErrServerClosed) || errors.Is(err, net.ErrClosed) {
		return nil
	}
	return err
}

// shareSyncer queries thurmd's local Unix socket via Request::ListShares so test gateways
// always know the live active share set without needing thurm-tailnet.
type shareSyncer struct {
	socket string
	gws    []*gateway.Gateway

	mu     sync.Mutex
	conn   net.Conn
	nextID uint64
	last   []string
	hasSet bool
}

func newShareSyncer(socket string, gws []*gateway.Gateway) *shareSyncer {
	return &shareSyncer{
		socket: socket,
		gws:    gws,
		nextID: 1,
	}
}

func (s *shareSyncer) loop() {
	t := time.NewTicker(100 * time.Millisecond)
	defer t.Stop()
	for range t.C {
		s.syncAndApply()
	}
}

func (s *shareSyncer) syncAndApply() {
	ids, err := s.syncOnce()
	if err != nil {
		return
	}
	s.apply(ids)
}

func (s *shareSyncer) apply(ids []string) {
	s.mu.Lock()
	unchanged := s.hasSet && slices.Equal(s.last, ids)
	if !unchanged {
		s.last = slices.Clone(ids)
		s.hasSet = true
	}
	s.mu.Unlock()
	if unchanged {
		return
	}
	for _, gw := range s.gws {
		gw.SetShares(ids)
	}
}

func (s *shareSyncer) syncOnce() ([]string, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	ids, err := s.querySharesLocked()
	if err != nil {
		s.closeLocked()
		ids, err = s.querySharesLocked()
		if err != nil {
			s.closeLocked()
			return nil, err
		}
	}
	slices.Sort(ids)
	return ids, nil
}

func (s *shareSyncer) closeLocked() {
	if s.conn != nil {
		_ = s.conn.Close()
		s.conn = nil
	}
}

func (s *shareSyncer) ensureConnLocked() (net.Conn, error) {
	if s.conn != nil {
		return s.conn, nil
	}
	conn, err := net.DialTimeout("unix", s.socket, 500*time.Millisecond)
	if err != nil {
		return nil, err
	}
	_ = conn.SetDeadline(time.Now().Add(500 * time.Millisecond))
	id := s.nextID
	s.nextID++
	if err := writeFrame(conn, encodeHello(id)); err != nil {
		_ = conn.Close()
		return nil, err
	}
	payload, err := readResponseFrame(conn, id)
	if err != nil {
		_ = conn.Close()
		return nil, err
	}
	if _, err := decodeHelloResponse(payload); err != nil {
		_ = conn.Close()
		return nil, err
	}
	s.conn = conn
	return conn, nil
}

func (s *shareSyncer) querySharesLocked() ([]string, error) {
	conn, err := s.ensureConnLocked()
	if err != nil {
		return nil, err
	}
	_ = conn.SetDeadline(time.Now().Add(500 * time.Millisecond))
	id := s.nextID
	s.nextID++
	if err := writeFrame(conn, encodeListShares(id)); err != nil {
		return nil, err
	}
	payload, err := readResponseFrame(conn, id)
	if err != nil {
		return nil, err
	}
	return decodeSharesResponse(payload)
}

func writeFrame(w io.Writer, payload []byte) error {
	var lenBuf [4]byte
	binary.LittleEndian.PutUint32(lenBuf[:], uint32(len(payload)))
	if _, err := w.Write(lenBuf[:]); err != nil {
		return err
	}
	_, err := w.Write(payload)
	return err
}

func readFrame(r io.Reader) ([]byte, error) {
	var lenBuf [4]byte
	if _, err := io.ReadFull(r, lenBuf[:]); err != nil {
		return nil, err
	}
	n := binary.LittleEndian.Uint32(lenBuf[:])
	if n > 16*1024*1024 {
		return nil, fmt.Errorf("frame too large: %d", n)
	}
	buf := make([]byte, n)
	if _, err := io.ReadFull(r, buf); err != nil {
		return nil, err
	}
	return buf, nil
}

// readResponseFrame skips ServerMessage::Event frames until it finds ServerMessage::Response
// matching wantID, returning the Result<Response, String> bytes.
func readResponseFrame(r io.Reader, wantID uint64) ([]byte, error) {
	for {
		frame, err := readFrame(r)
		if err != nil {
			return nil, err
		}
		rd := bytes.NewReader(frame)
		msgKind, err := readVarint(rd)
		if err != nil {
			return nil, err
		}
		if msgKind == 1 {
			// ServerMessage::Event: ignore and wait for our response.
			continue
		}
		if msgKind != 0 {
			return nil, fmt.Errorf("unexpected ServerMessage tag %d", msgKind)
		}
		id, err := readVarint(rd)
		if err != nil {
			return nil, err
		}
		if id != wantID {
			continue
		}
		rest, err := io.ReadAll(rd)
		if err != nil {
			return nil, err
		}
		return rest, nil
	}
}

func encodeHello(id uint64) []byte {
	var buf bytes.Buffer
	writeVarint(&buf, id)
	writeVarint(&buf, reqHello)
	writeString(&buf, "thurm-webtest")
	writeVarint(&buf, protocolVersion)
	buf.WriteByte(0) // ui = false
	writeVarint(&buf, 1)
	writeString(&buf, "share")
	return buf.Bytes()
}

func encodeListShares(id uint64) []byte {
	var buf bytes.Buffer
	writeVarint(&buf, id)
	writeVarint(&buf, reqListShares)
	return buf.Bytes()
}

func decodeHelloResponse(resultBytes []byte) (uint64, error) {
	rd := bytes.NewReader(resultBytes)
	tag, err := readVarint(rd)
	if err != nil {
		return 0, err
	}
	if tag == 1 {
		msg, _ := readString(rd)
		return 0, errors.New(msg)
	}
	if tag != 0 {
		return 0, fmt.Errorf("unexpected result tag %d", tag)
	}
	respTag, err := readVarint(rd)
	if err != nil {
		return 0, err
	}
	if respTag != respHello {
		return 0, fmt.Errorf("expected Hello response (%d), got %d", respHello, respTag)
	}
	return readVarint(rd)
}

func decodeSharesResponse(resultBytes []byte) ([]string, error) {
	rd := bytes.NewReader(resultBytes)
	tag, err := readVarint(rd)
	if err != nil {
		return nil, err
	}
	if tag == 1 {
		msg, _ := readString(rd)
		return nil, errors.New(msg)
	}
	if tag != 0 {
		return nil, fmt.Errorf("unexpected result tag %d", tag)
	}
	respTag, err := readVarint(rd)
	if err != nil {
		return nil, err
	}
	if respTag != respShares {
		return nil, fmt.Errorf("expected Shares response (%d), got %d", respShares, respTag)
	}
	count, err := readVarint(rd)
	if err != nil {
		return nil, err
	}
	if count > 4096 {
		return nil, fmt.Errorf("too many shares: %d", count)
	}
	ids := make([]string, 0, count)
	for i := uint64(0); i < count; i++ {
		id, err := readString(rd)
		if err != nil {
			return nil, err
		}
		if err := skipShareInfoTail(rd); err != nil {
			return nil, err
		}
		ids = append(ids, id)
	}
	return ids, nil
}

func skipShareInfoTail(rd *bytes.Reader) error {
	// scope: ShareScope (enum tag + u64)
	if _, err := readVarint(rd); err != nil {
		return err
	}
	if _, err := readVarint(rd); err != nil {
		return err
	}
	// mode: ShareMode (enum tag)
	if _, err := readVarint(rd); err != nil {
		return err
	}
	// label: Option<String>
	if err := skipOptionString(rd); err != nil {
		return err
	}
	// created_at_ms, expires_at_ms, peer_count
	for i := 0; i < 3; i++ {
		if _, err := readVarint(rd); err != nil {
			return err
		}
	}
	// pending_control_requests: Vec<ShareControlRequest>
	reqCount, err := readVarint(rd)
	if err != nil {
		return err
	}
	for i := uint64(0); i < reqCount; i++ {
		if _, err := readVarint(rd); err != nil { // request_id
			return err
		}
		if _, err := readString(rd); err != nil { // share_id
			return err
		}
		if _, err := readVarint(rd); err != nil { // peer_id
			return err
		}
		if _, err := readString(rd); err != nil { // peer_display
			return err
		}
		if err := skipOptionString(rd); err != nil { // peer_node
			return err
		}
		if err := skipOptionString(rd); err != nil { // reason
			return err
		}
		if _, err := readVarint(rd); err != nil { // scope tag
			return err
		}
		if _, err := readVarint(rd); err != nil { // scope id
			return err
		}
		if _, err := readVarint(rd); err != nil { // requested_at_ms
			return err
		}
	}
	return nil
}

func skipOptionString(rd *bytes.Reader) error {
	has, err := readVarint(rd)
	if err != nil {
		return err
	}
	if has == 0 {
		return nil
	}
	if has != 1 {
		return fmt.Errorf("invalid option tag %d", has)
	}
	_, err = readString(rd)
	return err
}

func writeVarint(buf *bytes.Buffer, v uint64) {
	for v >= 0x80 {
		buf.WriteByte(byte(v) | 0x80)
		v >>= 7
	}
	buf.WriteByte(byte(v))
}

func writeString(buf *bytes.Buffer, s string) {
	writeVarint(buf, uint64(len(s)))
	buf.WriteString(s)
}

func readVarint(rd *bytes.Reader) (uint64, error) {
	var out uint64
	var shift uint
	for i := 0; i < 10; i++ {
		b, err := rd.ReadByte()
		if err != nil {
			return 0, err
		}
		out |= uint64(b&0x7F) << shift
		if b&0x80 == 0 {
			return out, nil
		}
		shift += 7
	}
	return 0, errors.New("varint overflow")
}

func readString(rd *bytes.Reader) (string, error) {
	n, err := readVarint(rd)
	if err != nil {
		return "", err
	}
	if n > 1024*1024 {
		return "", fmt.Errorf("string too long: %d", n)
	}
	b := make([]byte, n)
	if _, err := io.ReadFull(rd, b); err != nil {
		return "", err
	}
	return string(b), nil
}
