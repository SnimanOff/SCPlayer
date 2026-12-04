//go:build !ci

package weblogin

/*
#include <stdint.h>
#include <stdlib.h>
int scLoginWindow(const char *script, const char *url, uintptr_t session);
*/
import "C"

import (
	"crypto/rand"
	"encoding/json"
	"fmt"
	"os"
	"runtime/cgo"
	"unsafe"

	// Links libwebview and locks the GUI's main OS thread.
	_ "github.com/webview/webview_go"
)

func Run() int {
	session := windowSession{nonce: rand.Text(), stale: os.Getenv(staleVariable)}
	handle := cgo.NewHandle(&session)
	defer handle.Delete()
	script := C.CString(fmt.Sprintf(captureScript, session.nonce))
	defer C.free(unsafe.Pointer(script))
	url := C.CString(signInURL)
	defer C.free(unsafe.Pointer(url))
	if C.scLoginWindow(script, url, C.uintptr_t(handle)) == 0 {
		return exitNoWebview
	}
	if session.token == "" {
		return exitCancelled
	}
	if _, err := fmt.Fprintln(os.Stdout, session.token); err != nil {
		return 1
	}
	return 0
}

//export scReceiveSession
func scReceiveSession(handle C.uintptr_t, message *C.char) C.int {
	var args []string
	if err := json.Unmarshal([]byte(C.GoString(message)), &args); err != nil || len(args) != 2 {
		return 0
	}
	if cgo.Handle(handle).Value().(*windowSession).accept(args[0], args[1]) {
		return 1
	}
	return 0
}
