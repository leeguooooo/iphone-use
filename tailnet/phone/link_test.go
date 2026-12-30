//go:build integration

package main

import (
	"fmt"
	"io"
	"net"
	"net/http"
	"testing"
	"time"

	"github.com/tailscale/tailcat"
	"tailscale.com/net/netns"
	"tailscale.com/tstest/integration"
	"tailscale.com/types/key"
	"tailscale.com/types/logger"
)

func TestALinkLeadsToTheMacAndEndsWithClose(t *testing.T) {
	netns.SetEnabled(false)
	t.Cleanup(func() { netns.SetEnabled(true) })
	phone := key.NewNode()
	srv := &tailcat.Server{Region: integration.RunDERPAndSTUN(t, logger.Discard, "127.0.0.1").Regions[1], Logf: logger.Discard}
	srv.AllowClient = func(k key.NodePublic) bool { return k == phone.Public() }
	ln, err := srv.Listen(t.Context(), "tcp", ":80")
	if err != nil {
		t.Fatal(err)
	}
	defer srv.Close()
	go http.Serve(ln, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { io.WriteString(w, r.URL.Path) }))

	private := func(k key.NodePrivate) string { b, _ := k.MarshalText(); return string(b) }
	if _, err := openLink("tcnonsense", private(phone), time.Second); err == nil {
		t.Fatal("nonsense was an address")
	}
	if _, err := openLink(string(srv.TailcatAddr()), private(key.NewNode()), 3*time.Second); err == nil {
		t.Fatal("a phone the Mac does not know got a link")
	}
	l, err := openLink(string(srv.TailcatAddr()), private(phone), 20*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	url := fmt.Sprintf("http://127.0.0.1:%d/pair", l.port())
	for range 3 {
		r, err := (&http.Client{Timeout: 10 * time.Second, Transport: &http.Transport{DisableKeepAlives: true}}).Get(url)
		if err != nil {
			t.Fatal(err)
		}
		b, _ := io.ReadAll(r.Body)
		r.Body.Close()
		if string(b) != "/pair" {
			t.Fatalf("%q", b)
		}
	}
	port := l.port()
	l.close()
	if c, err := net.DialTimeout("tcp", fmt.Sprintf("127.0.0.1:%d", port), time.Second); err == nil {
		c.Close()
		t.Fatal("the port is still open")
	}
}
