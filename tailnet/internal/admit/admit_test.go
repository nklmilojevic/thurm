package admit

import (
	"errors"
	"testing"
)

func TestOwnerOnly(t *testing.T) {
	p := Policy{OwnerID: 7, AllowFlag: "allow_tailnet_members"}
	if err := p.Check(Caller{UserID: 7, LoginName: "me@example.com"}); err != nil {
		t.Fatalf("owner refused: %v", err)
	}
	err := p.Check(Caller{UserID: 8, LoginName: "you@example.com"})
	if !errors.Is(err, ErrForbidden) {
		t.Fatalf("other user admitted: %v", err)
	}
	if err := p.Check(Caller{UserID: 7, Tags: []string{"tag:ci"}}); !errors.Is(err, ErrForbidden) {
		t.Fatalf("tagged caller admitted: %v", err)
	}
}

func TestAllowAll(t *testing.T) {
	p := Policy{OwnerID: 7, AllowAll: true}
	for _, c := range []Caller{{UserID: 8}, {Tags: []string{"tag:ci"}}} {
		if err := p.Check(c); err != nil {
			t.Fatalf("%+v refused: %v", c, err)
		}
	}
}

func TestTaggedOwnerAdmitsNobody(t *testing.T) {
	p := Policy{OwnerID: 7, OwnerTags: []string{"tag:thurm"}, AllowFlag: "allow_tailnet_members"}
	if p.Validate() == nil {
		t.Fatal("owner-only on a tagged node validated")
	}
	if err := p.Check(Caller{UserID: 7}); !errors.Is(err, ErrForbidden) {
		t.Fatalf("admitted on a tagged node: %v", err)
	}
	p.AllowAll = true
	if p.Validate() != nil {
		t.Fatal("allow-all on a tagged node refused")
	}
}

func TestOwnerByLogin(t *testing.T) {
	p := Policy{OwnerLogin: "Me@Example.com"}
	if err := p.Check(Caller{LoginName: "me@example.com"}); err != nil {
		t.Fatalf("owner refused: %v", err)
	}
	if err := p.Check(Caller{LoginName: "you@example.com"}); !errors.Is(err, ErrForbidden) {
		t.Fatalf("other login admitted: %v", err)
	}
	if err := (Policy{}).Check(Caller{}); !errors.Is(err, ErrForbidden) {
		t.Fatalf("unknown owner admitted an anonymous caller: %v", err)
	}
}

func TestIsOwner(t *testing.T) {
	owner := Caller{UserID: 7, LoginName: "me@example.com"}
	other := Caller{UserID: 8, LoginName: "you@example.com"}
	taggedOwner := Caller{UserID: 7, LoginName: "me@example.com", Tags: []string{"tag:ci"}}

	// Owner by UserID matches regardless of AllowAll.
	for _, allowAll := range []bool{false, true} {
		p := Policy{OwnerID: 7, AllowAll: allowAll}
		if !p.IsOwner(owner) {
			t.Fatalf("owner rejected (allowAll=%v)", allowAll)
		}
		if p.IsOwner(other) {
			t.Fatalf("non-owner marked owner (allowAll=%v)", allowAll)
		}
		if p.IsOwner(taggedOwner) {
			t.Fatalf("tagged caller marked owner (allowAll=%v)", allowAll)
		}
		// Tagged node/host has no owner even when AllowAll is true.
		taggedHost := Policy{OwnerID: 7, OwnerTags: []string{"tag:thurm"}, AllowAll: allowAll}
		if taggedHost.IsOwner(owner) {
			t.Fatalf("owner admitted on tagged host (allowAll=%v)", allowAll)
		}
	}

	// Owner by OwnerLogin (used behind tailscale serve where OwnerID == 0).
	servePolicy := Policy{OwnerLogin: "Me@Example.com", AllowAll: true}
	if !servePolicy.IsOwner(Caller{LoginName: "me@example.com"}) {
		t.Fatal("serve owner rejected")
	}
	if servePolicy.IsOwner(Caller{LoginName: "you@example.com"}) {
		t.Fatal("serve non-owner marked owner")
	}
	if servePolicy.IsOwner(Caller{LoginName: "me@example.com", Tags: []string{"tag:ci"}}) {
		t.Fatal("serve tagged caller marked owner")
	}

	// When OwnerID != 0, matching login alone without matching UserID is rejected.
	if (Policy{OwnerID: 7, OwnerLogin: "me@example.com", AllowAll: true}).IsOwner(Caller{LoginName: "me@example.com"}) {
		t.Fatal("zero UserID matched when OwnerID != 0")
	}

	// Empty policy never matches an anonymous caller.
	if (Policy{AllowAll: true}).IsOwner(Caller{}) {
		t.Fatal("empty policy marked empty caller as owner")
	}
}
