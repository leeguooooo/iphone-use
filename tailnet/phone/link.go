// Package main is the phone's side of tailcat, as a C library for the iPhone
// app: a port on the phone's loopback that leads to the paired Mac's daemon.
package main

import (
	"context"
	"errors"
	"io"
	"net"
	"sync"
	"time"

	"github.com/tailscale/tailcat"
	"tailscale.com/types/key"
)

const macPort = 80

// link is one tunnel. The listener takes plain connections of this phone; the
// daemon behind it still asks every one of them for its session.
type link struct {
	ln     net.Listener
	client *tailcat.Client
	stop   context.CancelFunc
	wg     sync.WaitGroup
}

// openLink returns once the Mac has let a connection through, so an address
// that leads nowhere is an error here and not a page that never loads.
func openLink(address, private string, patience time.Duration) (*link, error) {
	if _, err := tailcat.ParseAddr(tailcat.Addr(address)); err != nil {
		return nil, err
	}
	var k key.NodePrivate
	if err := k.UnmarshalText([]byte(private)); err != nil {
		return nil, errors.New("bad key")
	}
	client := &tailcat.Client{Server: tailcat.Addr(address), Key: k, Logf: func(string, ...any) {}}
	reach, cancel := context.WithTimeout(context.Background(), patience)
	defer cancel()
	first, err := client.DialTCPPort(reach, macPort)
	if err != nil {
		client.Close()
		return nil, err
	}
	first.Close()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		client.Close()
		return nil, err
	}
	ctx, stop := context.WithCancel(context.Background())
	l := &link{ln: ln, client: client, stop: stop}
	l.wg.Add(1)
	go func() {
		defer l.wg.Done()
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go l.carry(ctx, c)
		}
	}()
	return l, nil
}

func (l *link) carry(ctx context.Context, c net.Conn) {
	defer c.Close()
	dial, cancel := context.WithTimeout(ctx, 10*time.Second)
	mac, err := l.client.DialTCPPort(dial, macPort)
	cancel()
	if err != nil {
		return
	}
	defer mac.Close()
	defer context.AfterFunc(ctx, func() { c.Close(); mac.Close() })()
	// Either side ending ends both: HTTP needs no half-open connections.
	done := make(chan struct{}, 2)
	go func() { io.Copy(mac, c); done <- struct{}{} }()
	go func() { io.Copy(c, mac); done <- struct{}{} }()
	<-done
}

func (l *link) port() int { return l.ln.Addr().(*net.TCPAddr).Port }

func (l *link) close() {
	l.stop()
	l.ln.Close()
	l.wg.Wait()
	l.client.Close()
}
