# paseo-et-tunnel

Local Expo module (`PaseoEtTunnel`). It does the native work behind the V5 direct connection: byte streams over TCP or an ET tunnel, SSH command exec with a pinned host key, a per-channel zstd decoder, Ed25519 key generation, and secret storage.

## Vendoring the ET SDK

The ET tunnel SDK is not in this repo. Without it the module still builds: `etAvailable()` returns `false`, and `openTunnel` and `sshExec` reject with `ERR_ET_UNAVAILABLE`. TCP, zstd, key generation and secrets keep working.

```bash
node packages/app/modules/paseo-et-tunnel/scripts/vendor-et-sdk.mjs            # both platforms
node packages/app/modules/paseo-et-tunnel/scripts/vendor-et-sdk.mjs --ios      # or --android
node packages/app/modules/paseo-et-tunnel/scripts/vendor-et-sdk.mjs --clean    # back to the stub build
```

The script reads `$ET_TUNNEL_SDK` (default: an `et-tunnel-sdk` checkout next to this repo). Build the SDK with the SSH feature first:

- iOS: `mobile/swift/scripts/build-xcframework.sh` on macOS, or point `ET_TUNNEL_SWIFTPM` at an extracted `ETTunnel-SwiftPM-ssh.zip`.
- Android: `./gradlew :sdk:assembleRelease` in `mobile/android`, or point `ET_TUNNEL_AAR` at the AAR.

Vendored files land in `ios/vendor/` and `android/vendor/`. Both are gitignored. Run `pod install` or a Gradle sync afterwards. The podspec and `build.gradle` decide at configure time whether the SDK is present.

## SSH exec

- iOS: `ios/et/paseo_ssh_exec.c` calls the libssh2 that is statically linked into `CETTunnel.xcframework`. If an SDK build stops exporting those symbols, the iOS link fails.
- Android: the SDK's JNI library hides libssh2, so `sshExec` uses JSch (`com.github.mwiede:jsch`) with Bouncy Castle for Ed25519 and X25519.

Both platforms compare the server's host key blob with `hostKeyB64` before authenticating. A mismatch rejects with `ERR_SSH_HOST_KEY_MISMATCH`. stdout is capped at 1 MiB. `sshExec` needs the vendored SDK on both platforms.

## Network changes

The module watches the network path itself (`NWPathMonitor` on iOS, the default-network callback on Android) and calls the SDK's `pathChanged()` on every open stream when the path changes. ET then recovers at once instead of waiting for its 10-second dead-path timeout. JS can also call `pathChanged(id)`. The incoming catchup cap stays at the SDK's mobile default of 16 MiB.

## zstd

`cpp/zstd` is the decompression half of zstd 1.6.0 (BSD, see `cpp/zstd/LICENSE`). `cpp/paseo_zstd.c` mirrors the daemon codec limits in `rust/crates/protocol/src/codec.rs`: window log max 20 and 64 MiB of output per call. One decoder handle serves one channel and accepts concatenated frames split at any byte.

## Error codes

| Code                                               | Raised by                                                                                                                                                      |
| -------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ERR_ET_INVALID_ARGUMENT` … `ERR_ET_UNAVAILABLE`   | SDK status 1–11, in order: INVALID_ARGUMENT, CONNECT_FAILED, AUTH_FAILED, TARGET_REFUSED, TIMEOUT, SESSION_LOST, CLOSED, IO, BUSY, LIMIT_EXCEEDED, UNAVAILABLE |
| `ERR_ET_CLOSED`                                    | `read`/`write` on an unknown or closed stream id                                                                                                               |
| `ERR_SSH_HOST_KEY_MISMATCH`, `ERR_SSH_AUTH_FAILED` | `sshExec` only. `openTunnel` reports both as `ERR_ET_AUTH_FAILED` because the SDK does not tell them apart                                                     |
| `ERR_TCP`                                          | `openTcp` and TCP stream I/O                                                                                                                                   |
| `ERR_ZSTD`                                         | `zstdCreate`, `zstdDecompress`                                                                                                                                 |
| `ERR_SECRET`                                       | `secretGet`, `secretSet`, `secretDelete`                                                                                                                       |

Secrets live in the iOS Keychain (service `sh.paseo.et`, this device only) and on Android in SharedPreferences encrypted with an AndroidKeyStore AES-GCM key.
