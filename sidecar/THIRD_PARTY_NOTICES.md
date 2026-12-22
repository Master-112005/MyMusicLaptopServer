# Third-party notices — bundled Tailscale helper

HomeTunes embeds a small Go helper (`hometunes-tailscale.exe`, built from this
`sidecar/` folder) so built-in Tailscale works without installing the Tailscale
app. The helper is distributed inside `HomeTunes.exe` and unpacked to
`%LOCALAPPDATA%\HomeTunes\bin\` at runtime.

The helper links the following open-source components. Copyright and license
texts are available in the respective upstream repositories and in the Go
module cache (`%GOPATH%\pkg\mod`) after `go mod download`.

| Component | Version | License |
| --- | --- | --- |
| Tailscale (`tailscale.com`, including `tsnet`) | v1.106.7 | BSD-3-Clause |
| gVisor (`gvisor.dev/gvisor`) | v0.0.0-20261117040555-0303b2605d5e | Apache-2.0 |
| wireguard-go (`github.com/tailscale/wireguard-go`) | v0.0.0-20261204003109-5d2f71d36889 | BSD-3-Clause |
| Go standard library | Go 1.27.5 | BSD-3-Clause |
| `golang.org/x/crypto`, `x/net`, `x/sys`, `x/text`, `x/time`, `x/sync`, `x/oauth2`, `x/exp`, `x/term` | see `go.mod` | BSD-3-Clause |
| `github.com/klauspost/compress` | v1.20.2 | BSD-3-Clause / Apache-2.0 / MIT |
| `github.com/fxamacker/cbor/v2` | v2.9.3 | Apache-2.0 |
| `github.com/gaissmai/bart` | v0.29.0 | MIT |
| `github.com/go-json-experiment/json` | v0.0.0-20260820222146-c27c302e5fc3 | BSD-3-Clause |
| `github.com/google/btree` | v1.1.3 | Apache-2.0 |
| `github.com/hdevalence/ed25519consensus` | v0.2.0 | BSD-3-Clause |
| `filippo.io/edwards25519` | v1.2.0 | BSD-3-Clause |
| `go4.org/mem`, `go4.org/netipx` | see `go.mod` | Apache-2.0 |
| `golang.zx2c4.com/wintun` | v0.0.0-20230126152724-0fa3db229ce2 | MIT |
| `golang.zx2c4.com/wireguard/windows` | v1.0.1 | MIT |
| `github.com/tailscale/hujson`, `certstore`, `go-winio` | see `go.mod` | BSD-3-Clause / MIT |
| `github.com/alexbrainman/sspi` | v0.0.0-20250919150558-7d374ff0d59e | BSD-3-Clause |
| `github.com/dblohm7/wingoes` | v0.0.0-20260526185140-fb298caac7ca | BSD-3-Clause |
| `github.com/digitalocean/go-smbios` / `u-root/uio` / `u-root` | see `go.mod` | BSD-3-Clause |
| `github.com/creachadair/msync`, `github.com/coder/websocket`, `github.com/mitchellh/go-ps`, `github.com/pires/go-proxyproto`, `github.com/huin/goupnp`, `github.com/golang/groupcache` | see `go.mod` | MIT / BSD-3-Clause / ISC / Apache-2.0 |

The exact module versions and checksums are pinned in `go.mod` and `go.sum`.
Tailscale, wireguard-go and the Go standard library are Copyright their
respective authors; see their `LICENSE` files for the full BSD-3-Clause text.
gVisor is Copyright The gVisor Authors and licensed under Apache-2.0.

No Tailscale auth key, node state or user credential is embedded in the helper
or in `HomeTunes.exe`.
