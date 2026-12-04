package weblogin

import "testing"

func TestWindowSessionRequiresNonceAndFreshToken(t *testing.T) {
	s := windowSession{nonce: "only-for-top-level-soundcloud", stale: "previous-synthetic-token"}
	if s.accept("other-origin", "synthetic-token-123") || s.accept(s.nonce, s.stale) || s.accept(s.nonce, "") {
		t.Fatal("invalid reply accepted")
	}
	if !s.accept(s.nonce, "synthetic-token-123") || s.accept(s.nonce, "another-synthetic-token") || s.token != "synthetic-token-123" {
		t.Fatal("expected exactly one valid reply")
	}
}
