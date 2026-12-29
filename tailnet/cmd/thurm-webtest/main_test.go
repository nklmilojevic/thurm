package main

import (
	"bytes"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"testing"
)

// parseRustEnumIndices extracts variantName -> discriminantIndex from `pub enum <name> { ... }`.
func parseRustEnumIndices(t *testing.T, src, enumName string) map[string]uint64 {
	t.Helper()
	needle := "pub enum " + enumName + " {"
	start := strings.Index(src, needle)
	if start < 0 {
		t.Fatalf("could not find %q in proto source", needle)
	}
	i := start + len(needle)
	depth := 1
	indices := map[string]uint64{}
	var nextIdx uint64
	expectIdent := true

	isIdentStart := func(b byte) bool {
		return (b >= 'A' && b <= 'Z') || (b >= 'a' && b <= 'z') || b == '_'
	}
	isIdentCont := func(b byte) bool {
		return isIdentStart(b) || (b >= '0' && b <= '9')
	}

	for i < len(src) && depth > 0 {
		// Skip whitespace.
		if src[i] == ' ' || src[i] == '\t' || src[i] == '\r' || src[i] == '\n' {
			i++
			continue
		}
		// Skip line comments.
		if i+1 < len(src) && src[i] == '/' && src[i+1] == '/' {
			nl := strings.IndexByte(src[i:], '\n')
			if nl < 0 {
				break
			}
			i += nl + 1
			continue
		}
		// Skip block comments.
		if i+1 < len(src) && src[i] == '/' && src[i+1] == '*' {
			end := strings.Index(src[i+2:], "*/")
			if end < 0 {
				break
			}
			i += 2 + end + 2
			continue
		}
		// Skip string literals.
		if src[i] == '"' {
			i++
			for i < len(src) && src[i] != '"' {
				if src[i] == '\\' {
					i++
				}
				i++
			}
			if i < len(src) {
				i++
			}
			continue
		}
		// Skip attributes (#[...]) at enum top level.
		if depth == 1 && src[i] == '#' && i+1 < len(src) && src[i+1] == '[' {
			i += 2
			attrDepth := 1
			for i < len(src) && attrDepth > 0 {
				if src[i] == '"' {
					i++
					for i < len(src) && src[i] != '"' {
						if src[i] == '\\' {
							i++
						}
						i++
					}
				} else if src[i] == '[' {
					attrDepth++
				} else if src[i] == ']' {
					attrDepth--
				}
				i++
			}
			continue
		}

		switch src[i] {
		case '{', '(':
			depth++
			i++
		case '}', ')':
			depth--
			i++
		case ',':
			if depth == 1 {
				expectIdent = true
			}
			i++
		default:
			if depth == 1 && expectIdent && isIdentStart(src[i]) {
				j := i + 1
				for j < len(src) && isIdentCont(src[j]) {
					j++
				}
				name := src[i:j]
				indices[name] = nextIdx
				nextIdx++
				expectIdent = false
				i = j
			} else {
				i++
			}
		}
	}
	return indices
}

func TestPostcardConstantsMatchProto(t *testing.T) {
	protoPath := filepath.Join("..", "..", "..", "crates", "thurm-proto", "src", "lib.rs")
	raw, err := os.ReadFile(protoPath)
	if err != nil {
		if os.IsNotExist(err) {
			t.Skipf("proto source %s not present", protoPath)
		}
		t.Fatal(err)
	}
	src := string(raw)

	reProtoVer := regexp.MustCompile(`pub const PROTOCOL_VERSION:\s*u32\s*=\s*(\d+);`)
	m := reProtoVer.FindStringSubmatch(src)
	if len(m) != 2 {
		t.Fatal("could not locate PROTOCOL_VERSION in thurm-proto/src/lib.rs")
	}
	protoVer, err := strconv.ParseUint(m[1], 10, 64)
	if err != nil {
		t.Fatal(err)
	}
	if protocolVersion != protoVer {
		t.Fatalf("protocolVersion = %d, want %d", protocolVersion, protoVer)
	}

	reqIndices := parseRustEnumIndices(t, src, "Request")
	if got, ok := reqIndices["Hello"]; !ok || got != reqHello {
		t.Fatalf("Request::Hello index = (%d, %v), want %d", got, ok, reqHello)
	}
	if got, ok := reqIndices["ListShares"]; !ok || got != reqListShares {
		t.Fatalf("Request::ListShares index = (%d, %v), want %d", got, ok, reqListShares)
	}

	respIndices := parseRustEnumIndices(t, src, "Response")
	if got, ok := respIndices["Hello"]; !ok || got != respHello {
		t.Fatalf("Response::Hello index = (%d, %v), want %d", got, ok, respHello)
	}
	if got, ok := respIndices["Shares"]; !ok || got != respShares {
		t.Fatalf("Response::Shares index = (%d, %v), want %d", got, ok, respShares)
	}
}

func TestPostcardCodecRoundtrips(t *testing.T) {
	helloPayload := encodeHello(7)
	rd := bytes.NewReader(helloPayload)
	id, err := readVarint(rd)
	if err != nil || id != 7 {
		t.Fatalf("hello id = (%d, %v), want 7", id, err)
	}
	tag, err := readVarint(rd)
	if err != nil || tag != reqHello {
		t.Fatalf("hello tag = (%d, %v), want %d", tag, err, reqHello)
	}
	client, err := readString(rd)
	if err != nil || client != "thurm-webtest" {
		t.Fatalf("hello client = (%q, %v)", client, err)
	}

	listPayload := encodeListShares(9)
	rdList := bytes.NewReader(listPayload)
	lid, err := readVarint(rdList)
	if err != nil || lid != 9 {
		t.Fatalf("list id = (%d, %v), want 9", lid, err)
	}
	ltag, err := readVarint(rdList)
	if err != nil || ltag != reqListShares {
		t.Fatalf("list tag = (%d, %v), want %d", ltag, err, reqListShares)
	}

	// Build a framed stream with an intervening Event frame before the Shares response.
	var stream bytes.Buffer
	var ev bytes.Buffer
	writeVarint(&ev, 1) // ServerMessage::Event
	writeVarint(&ev, 38)
	writeString(&ev, "ignored-event")
	if err := writeFrame(&stream, ev.Bytes()); err != nil {
		t.Fatal(err)
	}

	var resp bytes.Buffer
	writeVarint(&resp, 0)          // ServerMessage::Response
	writeVarint(&resp, 9)          // id
	writeVarint(&resp, 0)          // Result::Ok
	writeVarint(&resp, respShares) // Response::Shares
	writeVarint(&resp, 2)          // 2 ShareInfo items

	// Item 1: with label and 1 pending ShareControlRequest.
	writeString(&resp, "AbCdEf0123456789_-abcd")
	writeVarint(&resp, 0) // ShareScope::Pane
	writeVarint(&resp, 7)
	writeVarint(&resp, 0) // ShareMode::ReadOnly
	writeVarint(&resp, 1) // label Some
	writeString(&resp, "pair")
	writeVarint(&resp, 1700000000000)
	writeVarint(&resp, 1700001800000)
	writeVarint(&resp, 1) // peer_count
	writeVarint(&resp, 1) // 1 pending_control_request
	writeVarint(&resp, 42)
	writeString(&resp, "AbCdEf0123456789_-abcd")
	writeVarint(&resp, 5)
	writeString(&resp, "guest@example")
	writeVarint(&resp, 0) // peer_node None
	writeVarint(&resp, 1) // reason Some
	writeString(&resp, "run tests")
	writeVarint(&resp, 0) // ShareScope::Pane
	writeVarint(&resp, 7)
	writeVarint(&resp, 1700000000500)

	// Item 2: Workspace scope, no label, no pending requests.
	writeString(&resp, "ZyXwVu9876543210_-zyxw")
	writeVarint(&resp, 1) // ShareScope::Workspace
	writeVarint(&resp, 3)
	writeVarint(&resp, 1) // ShareMode::Interactive
	writeVarint(&resp, 0) // label None
	writeVarint(&resp, 1700000001000)
	writeVarint(&resp, 1700001801000)
	writeVarint(&resp, 0) // peer_count
	writeVarint(&resp, 0) // pending_control_requests

	if err := writeFrame(&stream, resp.Bytes()); err != nil {
		t.Fatal(err)
	}

	resultBytes, err := readResponseFrame(&stream, 9)
	if err != nil {
		t.Fatalf("readResponseFrame: %v", err)
	}
	ids, err := decodeSharesResponse(resultBytes)
	if err != nil {
		t.Fatalf("decodeSharesResponse: %v", err)
	}
	if len(ids) != 2 || ids[0] != "AbCdEf0123456789_-abcd" || ids[1] != "ZyXwVu9876543210_-zyxw" {
		t.Fatalf("decoded share ids = %v", ids)
	}
}
