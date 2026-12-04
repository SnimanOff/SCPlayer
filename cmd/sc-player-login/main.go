// Command sc-player-login opens the app-owned SoundCloud login window.
package main

import (
	"os"

	"sc_player/internal/weblogin"
)

func main() {
	os.Exit(weblogin.Run())
}
