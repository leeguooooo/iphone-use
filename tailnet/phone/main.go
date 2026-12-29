package main

/*
#include <stdlib.h>
*/
import "C"

import (
	"sync"
	"time"
	"unsafe"

	"tailscale.com/types/key"
)

var (
	mu    sync.Mutex
	links = map[int]*link{}
)

// ipu_tailcat_new_key returns a new private key; release it with ipu_tailcat_free.
//
//export ipu_tailcat_new_key
func ipu_tailcat_new_key() *C.char {
	b, err := key.NewNode().MarshalText()
	if err != nil {
		return nil
	}
	return C.CString(string(b))
}

// ipu_tailcat_public_key returns the public half of a private key, or NULL.
//
//export ipu_tailcat_public_key
func ipu_tailcat_public_key(private *C.char) *C.char {
	var k key.NodePrivate
	if private == nil || k.UnmarshalText([]byte(C.GoString(private))) != nil {
		return nil
	}
	return C.CString(k.Public().String())
}

// ipu_tailcat_open blocks until the Mac at address answers, for up to
// timeout_ms, and returns the port on 127.0.0.1 that leads there, or 0.
//
//export ipu_tailcat_open
func ipu_tailcat_open(address, private *C.char, timeoutMs C.int) C.int {
	if address == nil || private == nil {
		return 0
	}
	l, err := openLink(C.GoString(address), C.GoString(private), time.Duration(timeoutMs)*time.Millisecond)
	if err != nil {
		return 0
	}
	mu.Lock()
	defer mu.Unlock()
	links[l.port()] = l
	return C.int(l.port())
}

// ipu_tailcat_close ends the tunnel behind a port and everything in it.
//
//export ipu_tailcat_close
func ipu_tailcat_close(port C.int) {
	mu.Lock()
	l := links[int(port)]
	delete(links, int(port))
	mu.Unlock()
	if l != nil {
		l.close()
	}
}

//export ipu_tailcat_free
func ipu_tailcat_free(p *C.char) { C.free(unsafe.Pointer(p)) }

func main() {}
