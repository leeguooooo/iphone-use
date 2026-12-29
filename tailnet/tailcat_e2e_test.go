//go:build integration

package main

import (
	"context"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"testing"
	"time"

	"github.com/tailscale/tailcat"
	"tailscale.com/net/netns"
	"tailscale.com/tstest/integration"
	"tailscale.com/types/key"
	"tailscale.com/types/logger"
)

// The real helper behind a local relay: a phone pairs while the door is open,
// is let through once it is on the list, and is cut off when it is removed.
func TestTailcatEndToEnd(t *testing.T) {
	netns.SetEnabled(false)
	t.Cleanup(func() { netns.SetEnabled(true) })
	region, err := json.Marshal(integration.RunDERPAndSTUN(t, logger.Discard, "127.0.0.1").Regions[1])
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	regionFile, statusFile := filepath.Join(dir, "region.json"), filepath.Join(dir, "status.json")
	os.WriteFile(regionFile, region, 0o600)
	bin := buildHelper(t)
	start := func() (tailcatStatus, func()) {
		os.Remove(statusFile)
		cmd := exec.Command(bin, "tailcat", "--dir", dir, "--upstream", fakeDaemon(t).URL, "--status-file", statusFile, "--region-file", regionFile)
		cmd.Stderr = os.Stderr
		if err := cmd.Start(); err != nil {
			t.Fatal(err)
		}
		stop := func() { cmd.Process.Signal(os.Interrupt); cmd.Wait() }
		for deadline := time.Now().Add(60 * time.Second); time.Now().Before(deadline); time.Sleep(100 * time.Millisecond) {
			var st tailcatStatus
			if b, err := os.ReadFile(statusFile); err == nil && json.Unmarshal(b, &st) == nil && st.State == "running" {
				return st, stop
			}
		}
		stop()
		t.Fatal("the helper never ran")
		return tailcatStatus{}, nil
	}
	st, stop := start()

	phone := key.NewNode()
	client := func() (*http.Client, func()) {
		c := &tailcat.Client{Server: tailcat.Addr(st.Address), Key: phone, Logf: logger.Discard}
		hc := &http.Client{Timeout: 20 * time.Second, Transport: &http.Transport{
			DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) { return c.DialTCPPort(ctx, tailcatPort) }}}
		return hc, func() { hc.CloseIdleConnections(); c.Close() }
	}
	get := func(hc *http.Client, path string) (int, string) {
		r, err := hc.Get("http://mac" + path)
		if err != nil {
			t.Fatalf("%s: %v", path, err)
		}
		defer r.Body.Close()
		b, _ := io.ReadAll(r.Body)
		return r.StatusCode, string(b)
	}

	openDoor(t, dir, time.Now().Add(time.Minute))
	hc, done := client()
	if code, _ := get(hc, "/pair"); code != 200 {
		t.Fatalf("pairing: %d", code)
	}
	if code, _ := get(hc, "/agent/status"); code != 403 {
		t.Fatalf("not paired yet: %d", code)
	}
	list, _ := json.Marshal(map[string]any{"phones": []map[string]string{{"key": phone.Public().String()}}})
	os.WriteFile(filepath.Join(dir, phonesFile), list, 0o600)
	os.Remove(filepath.Join(dir, openFile))
	if code, body := get(hc, "/agent/status"); code != 200 || body == "" {
		t.Fatalf("paired: %d %s", code, body)
	}
	if code, body := get(hc, "/stream"); code != 200 || len(body) != 5*len("chunk-0\n") {
		t.Fatalf("stream: %d %q", code, body)
	}
	done()

	// The address outlives a restart: phones keep it.
	stop()
	again, stop := start()
	defer stop()
	if again.Address != st.Address {
		t.Fatal("a restart changed the address")
	}
	hc, done = client()
	defer done()
	if code, _ := get(hc, "/agent/status"); code != 200 {
		t.Fatal("not let in after a restart")
	}
	os.Remove(filepath.Join(dir, phonesFile))
	if code, _ := get(hc, "/agent/status"); code != 403 {
		t.Fatalf("removed: %d", code)
	}
}
