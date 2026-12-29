package main

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"testing/fstest"

	"github.com/nklmilojevic/thurm/tailnet/internal/web"
)

func TestFileBuildIsTheHexSHA256(t *testing.T) {
	path := filepath.Join(t.TempDir(), "helper")
	if err := os.WriteFile(path, []byte("abc"), 0o600); err != nil {
		t.Fatal(err)
	}
	got, err := fileBuild(path)
	if err != nil {
		t.Fatal(err)
	}
	// sha256("abc"), which thurmd's side of the comparison is tested against too.
	const want = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
	if got != want {
		t.Fatalf("fileBuild = %s, want %s", got, want)
	}
}

func TestSelfBuildFingerprintsTheRunningExecutable(t *testing.T) {
	exe, err := os.Executable()
	if err != nil {
		t.Skip(err)
	}
	want, err := fileBuild(exe)
	if err != nil {
		t.Fatal(err)
	}
	if got := selfBuild(); got != want || got == "" {
		t.Fatalf("selfBuild = %q, want %q", got, want)
	}
}

func TestNodeConfigIrohConnectOriginsWireAndCSP(t *testing.T) {
	raw := `{"id":1,"cmd":"config","node":{"enabled":true,"hostname":"box","web":true,"iroh_connect_origins":["https://relay.example.com","https://dns.iroh.link"]}}`
	var c command
	if err := json.Unmarshal([]byte(raw), &c); err != nil {
		t.Fatal(err)
	}
	if c.Node == nil || len(c.Node.IrohConnectOrigins) != 2 {
		t.Fatalf("expected 2 iroh_connect_origins, got %+v", c.Node)
	}
	h := web.HandlerWithOptions(fstest.MapFS{
		"index.html": {Data: []byte("<!doctype html>")},
	}, "https://box.tail1234.ts.net", web.Options{
		IrohConnectOrigins: c.Node.IrohConnectOrigins,
	})
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/", nil))
	csp := rec.Header().Get("Content-Security-Policy")
	want := "connect-src 'self' wss://box.tail1234.ts.net https://relay.example.com wss://relay.example.com https://dns.iroh.link wss://dns.iroh.link;"
	if !strings.Contains(csp, want) {
		t.Fatalf("production CSP %q missing %q", csp, want)
	}
}
