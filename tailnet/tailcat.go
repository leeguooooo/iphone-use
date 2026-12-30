package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io/fs"
	"log"
	"net"
	"net/http"
	"net/http/httputil"
	"net/url"
	"os"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/tailscale/tailcat"
	"tailscale.com/tailcfg"
	"tailscale.com/types/key"
)

// The tailcat mode reaches the daemon from any network without an account:
// tailcat is Tailscale's data plane alone. A phone is known by its key. The
// daemon puts it on the list (phones.json) when it pairs; everybody else gets
// at most the pairing routes, and only while a pairing code is out
// (open-until).

const (
	tailcatPort = 80
	keysFile    = "keys.json"
	phonesFile  = "phones.json"
	openFile    = "open-until"
)

// tailcatKeys is this Mac's identity: the address phones keep is made of it.
type tailcatKeys struct {
	Node   string `json:"node"`
	Shared string `json:"shared"`
	Region int    `json:"region"`
}

type tailcatStatus struct {
	Version   int    `json:"version"`
	PID       int    `json:"pid"`
	State     string `json:"state"`
	Address   string `json:"address,omitempty"`
	Region    string `json:"region,omitempty"`
	Error     string `json:"error,omitempty"`
	UpdatedAt string `json:"updated_at"`
}

// guest is what a caller may ask for.
type guest int

const (
	stranger guest = iota
	pairing
	paired
)

// expelled: a phone taken off the list goes even while the door is open for a
// new one; the new one stays.
func expelled(was, now guest) bool { return now == stranger || now < was }

// door answers who may come in, from the files the daemon writes. They are
// read for every question: phones come and go rarely, and an old answer would
// keep a removed phone in.
type door struct{ dir string }

func (d door) admits(nodeKey string) guest {
	if d.phones()[nodeKey] {
		return paired
	}
	b, err := os.ReadFile(filepath.Join(d.dir, openFile))
	if err != nil {
		return stranger
	}
	until, err := strconv.ParseInt(strings.TrimSpace(string(b)), 10, 64)
	if err != nil || time.Now().Unix() >= until {
		return stranger
	}
	return pairing
}

func (d door) phones() map[string]bool {
	var doc struct {
		Phones []struct {
			Key string `json:"key"`
		} `json:"phones"`
	}
	b, err := os.ReadFile(filepath.Join(d.dir, phonesFile))
	if err != nil || json.Unmarshal(b, &doc) != nil {
		return nil
	}
	known := make(map[string]bool, len(doc.Phones))
	for _, p := range doc.Phones {
		known[p.Key] = p.Key != ""
	}
	return known
}

// pairingPath: the only routes a phone that is not on the list may use.
func pairingPath(base, path string) bool {
	return path == base+"/pair" || path == base+"/pair/probe"
}

type peerCtxKey struct{}

// tailcatHandler proxies to the daemon what the caller may ask for.
func tailcatHandler(upstream *url.URL, base string, d door, errLog *log.Logger) http.Handler {
	proxy := &httputil.ReverseProxy{
		Rewrite: func(pr *httputil.ProxyRequest) {
			pr.SetURL(upstream)
			pr.Out.URL.Path, pr.Out.URL.RawPath = pr.In.URL.Path, pr.In.URL.RawPath
			pr.Out.Host = pr.In.Host
			sanitizeHeaders(pr.Out.Header)
			ip, _, _ := net.SplitHostPort(pr.In.RemoteAddr)
			pr.Out.Header.Set("X-Forwarded-Proto", "http")
			pr.Out.Header.Set("X-Forwarded-Host", pr.In.Host)
			pr.Out.Header.Set("X-Forwarded-For", ip)
			pr.Out.Header.Set("X-Iphone-Use-Via", "tailcat")
		},
		FlushInterval: -1, // h264 / MJPEG streams: never buffer
		ErrorLog:      errLog,
		ErrorHandler: func(w http.ResponseWriter, r *http.Request, err error) {
			errLog.Printf("upstream: %v", err)
			writeJSONError(w, http.StatusBadGateway, "daemon_unreachable", "the iphone-use daemon is not reachable")
		},
	}
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		peer, _ := r.Context().Value(peerCtxKey{}).(string)
		who := stranger
		if peer != "" {
			who = d.admits(peer)
		}
		if who != paired && !(who == pairing && pairingPath(base, r.URL.Path)) {
			writeJSONError(w, http.StatusForbidden, "tailcat_forbidden", "this phone is not paired with this Mac; scan its QR code again")
			return
		}
		proxy.ServeHTTP(w, r)
	})
}

func loadTailcatKeys(path string) (node key.NodePrivate, shared tailcat.PresharedKey, k tailcatKeys, err error) {
	b, err := os.ReadFile(path)
	if errors.Is(err, fs.ErrNotExist) {
		return key.NewNode(), tailcat.NewPresharedKey(), k, nil
	}
	if err == nil {
		err = json.Unmarshal(b, &k)
	}
	if err == nil {
		err = errors.Join(node.UnmarshalText([]byte(k.Node)), shared.UnmarshalText([]byte(k.Shared)))
	}
	if err != nil {
		// New keys would silently cut off every paired phone.
		err = fmt.Errorf("%s: %w", path, err)
	}
	return node, shared, k, err
}

// pickRegion keeps the relay the address names while it exists: phones hold on
// to that address.
func pickRegion(ctx context.Context, saved int, custom string) (*tailcfg.DERPRegion, error) {
	if custom != "" {
		b, err := os.ReadFile(custom)
		if err != nil {
			return nil, err
		}
		region := new(tailcfg.DERPRegion)
		return region, json.Unmarshal(b, region)
	}
	relays, err := tailcat.FetchDERPMap(ctx, tailcat.ExpandForServer)
	if err != nil {
		return nil, fmt.Errorf("relay list: %w", err)
	}
	if region := relays.Regions[tailcfg.DERPRegionID(saved)]; region != nil {
		return region, nil
	}
	id, err := tailcat.PickBestRegion(ctx, relays)
	if err != nil {
		return nil, fmt.Errorf("relay: %w", err)
	}
	if region := relays.Regions[id]; region != nil {
		return region, nil
	}
	return nil, errors.New("no relay answers")
}

func cmdTailcat(args []string) error {
	fl := flag.NewFlagSet("tailcat", flag.ExitOnError)
	dir := fl.String("dir", "", "directory of the keys and the list of phones")
	upstreamStr := fl.String("upstream", "", "daemon URL, e.g. http://127.0.0.1:44321")
	base := fl.String("base-path", "", "path prefix the daemon serves under")
	statusFile := fl.String("status-file", "", "where to write status JSON")
	regionFile := fl.String("region-file", "", "JSON of an own DERP region, instead of the public relays")
	fl.Parse(args)
	if *dir == "" || *upstreamStr == "" || *statusFile == "" {
		return errors.New("tailcat: --dir, --upstream and --status-file are required")
	}
	upstream, err := url.Parse(*upstreamStr)
	if err != nil || upstream.Host == "" {
		return fmt.Errorf("tailcat: bad --upstream %q", *upstreamStr)
	}
	if err := os.MkdirAll(*dir, 0o700); err != nil {
		return err
	}
	st := tailcatStatus{Version: 1, PID: os.Getpid(), State: stateStarting}
	writeStatus := func() {
		st.UpdatedAt = time.Now().UTC().Format(time.RFC3339)
		if err := writeJSONFile(*statusFile, st); err != nil {
			log.Printf("status file: %v", err)
		}
	}
	writeStatus()
	fail := func(err error) error {
		st.State, st.Error = stateError, err.Error()
		writeStatus()
		return err
	}

	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGTERM, syscall.SIGINT)
	defer stop()
	keysPath := filepath.Join(*dir, keysFile)
	node, shared, kept, err := loadTailcatKeys(keysPath)
	if err != nil {
		return fail(err)
	}
	startCtx, cancel := context.WithTimeout(ctx, 45*time.Second)
	defer cancel()
	region, err := pickRegion(startCtx, kept.Region, *regionFile)
	if err != nil {
		return fail(err)
	}
	d := door{*dir}
	var mu sync.Mutex
	type caller struct {
		key key.NodePublic
		was guest
	}
	connected := map[string]caller{}
	srv := &tailcat.Server{Key: node, PresharedKey: shared, Region: region, Logf: func(string, ...any) {}}
	srv.AllowClient = func(n key.NodePublic) bool {
		now := d.admits(n.String())
		if now == stranger {
			return false
		}
		mu.Lock()
		connected[n.String()] = caller{n, max(now, connected[n.String()].was)}
		mu.Unlock()
		return true
	}
	ln, err := srv.Listen(startCtx, "tcp", ":"+strconv.Itoa(tailcatPort))
	if err != nil {
		return fail(err)
	}
	defer srv.Close()
	nodeText, err1 := node.MarshalText()
	sharedText, err2 := shared.MarshalText()
	if err := errors.Join(err1, err2); err != nil {
		return fail(err)
	}
	next := tailcatKeys{Node: string(nodeText), Shared: string(sharedText), Region: int(region.RegionID)}
	if next != kept {
		if err := writeJSONFile(keysPath, next); err != nil {
			return fail(err)
		}
	}

	errLog := log.New(os.Stderr, "tailcat: ", log.LstdFlags)
	hs := &http.Server{
		Handler:           tailcatHandler(upstream, strings.TrimSuffix(*base, "/"), d, errLog),
		ReadHeaderTimeout: 30 * time.Second,
		ErrorLog:          errLog,
		ConnContext: func(ctx context.Context, c net.Conn) context.Context {
			if n, ok := srv.PeerKey(c.RemoteAddr()); ok {
				return context.WithValue(ctx, peerCtxKey{}, n.String())
			}
			return ctx
		},
	}
	served := make(chan error, 1)
	go func() { served <- hs.Serve(ln) }()

	st.State, st.Address, st.Region = stateRunning, string(srv.TailcatAddr()), region.RegionName
	tick := time.NewTicker(statusInterval)
	defer tick.Stop()
	for {
		writeStatus()
		select {
		case <-ctx.Done():
			st.State = stateStopped
			writeStatus()
			return nil
		case err := <-served:
			return fail(err)
		case <-tick.C:
			// A phone that was removed keeps nothing open, streams included.
			mu.Lock()
			for k, c := range connected {
				now := d.admits(k)
				if expelled(c.was, now) {
					srv.DisconnectClient(c.key)
					delete(connected, k)
				} else {
					connected[k] = caller{c.key, now}
				}
			}
			mu.Unlock()
		}
	}
}
