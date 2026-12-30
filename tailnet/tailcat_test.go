package main

import (
	"io"
	"log"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"testing"
	"time"

	"context"
)

func openDoor(t *testing.T, dir string, until time.Time) {
	t.Helper()
	if err := os.WriteFile(filepath.Join(dir, openFile), []byte(strconv.FormatInt(until.Unix(), 10)), 0o600); err != nil {
		t.Fatal(err)
	}
}

func TestDoorLetsInOnlyPhonesOnTheListAndPairingWhileACodeIsOut(t *testing.T) {
	d := door{t.TempDir()}
	if got := d.admits("nodekey:a"); got != stranger {
		t.Fatalf("no files: %v", got)
	}
	openDoor(t, d.dir, time.Now().Add(time.Minute))
	if got := d.admits("nodekey:a"); got != pairing {
		t.Fatalf("code out: %v", got)
	}
	openDoor(t, d.dir, time.Now().Add(-time.Second))
	if got := d.admits("nodekey:a"); got != stranger {
		t.Fatalf("code expired: %v", got)
	}
	os.WriteFile(filepath.Join(d.dir, phonesFile), []byte(`{"phones":[{"key":"nodekey:a"},{"key":""}]}`), 0o600)
	if d.admits("nodekey:a") != paired || d.admits("nodekey:b") != stranger || d.admits("") != stranger {
		t.Fatal("the list is not what decides")
	}
}

func TestTailcatHandlerLimitsAPhoneThatIsNotPaired(t *testing.T) {
	var seen http.Header
	daemon := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seen = r.Header
		io.WriteString(w, r.URL.Path)
	}))
	defer daemon.Close()
	up, _ := url.Parse(daemon.URL)
	d := door{t.TempDir()}
	openDoor(t, d.dir, time.Now().Add(time.Minute))
	os.WriteFile(filepath.Join(d.dir, phonesFile), []byte(`{"phones":[{"key":"known"}]}`), 0o600)
	h := tailcatHandler(up, "/ix", d, log.New(io.Discard, "", 0))
	ask := func(peer, path string) int {
		r := httptest.NewRequest("GET", path, nil)
		r.Header.Set("X-Forwarded-For", "9.9.9.9")
		r.Header.Set("X-Iphone-Use-Via", "spoof")
		r = r.WithContext(context.WithValue(r.Context(), peerCtxKey{}, peer))
		w := httptest.NewRecorder()
		h.ServeHTTP(w, r)
		return w.Code
	}
	for _, c := range []struct {
		peer, path string
		want       int
	}{
		{"known", "/ix/agent/status", 200},
		{"new", "/ix/pair", 200},
		{"new", "/ix/pair/probe", 200},
		{"new", "/ix/agent/status", 403},
		{"new", "/pair", 403},
		{"new", "/ix/pair/new", 403},
		{"new", "/ix/pair/../agent/status", 403},
		{"", "/ix/pair", 403},
	} {
		if got := ask(c.peer, c.path); got != c.want {
			t.Errorf("%q %s: %d, want %d", c.peer, c.path, got, c.want)
		}
	}
	ask("known", "/ix/x")
	if seen.Get("X-Iphone-Use-Via") != "tailcat" || seen.Get("X-Forwarded-For") == "9.9.9.9" {
		t.Errorf("forwarding headers: %v", seen)
	}
}

func TestDamagedKeysAreNotReplaced(t *testing.T) {
	p := filepath.Join(t.TempDir(), keysFile)
	os.WriteFile(p, []byte("{"), 0o600)
	if _, _, _, err := loadTailcatKeys(p); err == nil {
		t.Fatal("damaged keys were taken for none")
	}
}

func TestARemovedPhoneGoesEvenWhileTheDoorIsOpen(t *testing.T) {
	for _, c := range []struct {
		was, now guest
		want     bool
	}{{paired, pairing, true}, {paired, stranger, true}, {pairing, stranger, true},
		{pairing, pairing, false}, {pairing, paired, false}, {paired, paired, false}} {
		if got := expelled(c.was, c.now); got != c.want {
			t.Errorf("%v → %v: %v", c.was, c.now, got)
		}
	}
}
