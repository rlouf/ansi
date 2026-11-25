# ansi macOS App (Modern BeOS R5)

A calm, zero-FFI native Swift macOS app for supervising `ansi` background agents, inspired by BeOS R5's Stack & Tile yellow folder tabs.

## Architecture

- **Zero Rust FFI & zero external packages:** Speaks `ansi-namespace-v0` (`9P2000.L` over Unix domain socket) directly from pure Swift (`Sources/NineP`), and attaches to VM Bash shells via `ansi`'s local NDJSON terminal socket (`Sources/AnsiRuntime/TerminalClient.swift`).
- **Live updates with zero polling:** Parks a dedicated 9P reader on `journal/stream` and refreshes read-only snapshots (`status`, `sessions/index`, `sessions/{id}/status`) whenever durable events commit.
- **Borderless BeOS chrome:** Uses a transparent resizable `NSWindow` (`BeOSWindow`) so the signature cadmium-yellow folder tabs protrude above the window rectangle and act as the drag handle, paired with a quiet menu bar status item (`■ ANSI N`).

## Install to `/Applications`

Build a signed `Ansi.app` bundle (with a generated Modern BeOS R5 `AppIcon.icns`) and install it into `/Applications`:

```sh
cd apps/macos
./scripts/bundle.sh --install
open -a Ansi
```

To also package a drag-to-install disk image (`dist/Ansi.dmg`):

```sh
./scripts/bundle.sh --dmg
```

Set `ANSI_CODESIGN_IDENTITY="Developer ID Application: ..."` to sign with hardened runtime + timestamp for distribution/notarization.

## Run & Test

```sh
cd apps/macos
swift test
swift run AnsiApp
```

Or open `apps/macos/Package.swift` directly in Xcode.

To point the app at a non-default `ansi` state directory:

```sh
ANSI_STATE_DIR=/path/to/state swift run AnsiApp
```
