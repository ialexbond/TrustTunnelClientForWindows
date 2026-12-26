# The server program with our repairs

`trusttunnel_endpoint-x86_64.br` is the official TrustTunnel server 1.3.1 with the six patches in
this folder. It reports the version `1.3.1-mod.3`. The app carries it and offers it in the server
panel next to the official releases; installing an official version there takes the server back.

The protocol, the settings files and the command line are the official ones, so every client works
with it, and either program can take the place of the other without a change on the server.

License: Apache 2.0, as the original (`LICENSE`). Sources: <https://github.com/TrustTunnel/TrustTunnel>.

## What differs from 1.3.1

| Patch | What it repairs | Until when |
| --- | --- | --- |
| `0001` | A stream that was dropped at the wrong moment ended the whole server over HTTP/2. | In the official sources since December 2026, in no release yet. |
| `0002` | An HTTP/3 stream could stay open when its last packet was lost. | The same. |
| `0003` | With many UDP flows one quiet flow held back the answers of the others. | The same. |
| `0004` | Links in the older format whenever the older format can carry them, so older clients can open them. | The same. |
| `0005` | HTTP/3 under load, see below. | Ours. |
| `0006` | A greeting in several TLS records, see below. | Ours. |

`0001` to `0004` are commits of the official repository, taken over unchanged except for conflicts in
tests and the changelog. Each names its commit.

### HTTP/3 under load

Three changes in `lib/src/http3_codec.rs` and `lib/src/quic_multiplexer.rs`:

1. When a stream ended before its response headers could be sent, the server sent the end first. For a
   client that is an error of the whole connection, so every open stream broke. The headers now go
   first.
2. Response headers wait behind a busy download no longer: while headers are waiting, 4 KiB of the
   sending window are kept for them. Kept all the time, that reserve held a download at one initial
   window per round trip.
3. BBR replaces CUBIC as the congestion control of QUIC. CUBIC fills the queue of the line and halves
   its speed at every lost packet. `TRUSTTUNNEL_QUIC_CC=cubic` in the environment of the service brings
   it back.

Paced sending through `SO_TXTIME` was tried and left out: with the `fq` queue it halved the speed, and
up to a third of the small requests beside a download failed.

Eight downloads beside small requests, 80 ms round trip, client 1.3.0, server in a container:

| Line | Official 1.3.1 | This build |
| --- | --- | --- |
| 30 Mbit/s, long queue | 16 to 20 Mbit/s | 24 to 28 Mbit/s |
| 30 Mbit/s, short queue | 21 | 22 |
| 30 Mbit/s, 1 % loss | 12 to 13 | 24 to 26 |
| 200 Mbit/s | 18 | 45 |

The client had to repair its session with the official server in three of these runs, with this build in
none. Over HTTP/2 both are equal.

### A greeting in several TLS records

When the usual greeting gets no answer, our client puts the name of the server into two TLS records
(«Anti-DPI»). The official server looks for the client random in the first record only. As soon as
`rules.toml` has one rule with a prefix or a key, whoever it is for, it finds none, turns the client away
and closes without a word. `lib/src/tls_listener.rs` now reads records until the greeting is whole.

Data that is not a TLS handshake goes to `rustls` at once, which answers with an alert as other TLS servers
do. The official server waits ten seconds and closes in silence.

## Build

`bash build.sh` fetches the official release, applies the patches, builds in Docker and writes the
`.br` (brotli: 5.1 MB in the app, gzip takes 7.8). Then put the printed SHA-256 into `OWN_SHA256` in `src/ssh/endpoint_release.rs`; a test compares
the two. `bash build.sh test` runs the tests of the patched sources.

The program needs glibc 2.30 (Debian 11, Ubuntu 20.04 and newer) on an x86-64 server. The app starts it
on the server before the change, so a server that is too old keeps its program.

## A new official release

1. Change `RELEASE`, `COMMIT` and `VERSION` in `build.sh`; delete the patches the release contains.
2. Apply `0005` and `0006` to the new sources and repair what does not fit. The three files named above are
   the only ones they touch.
3. Run both forms of `build.sh`, and compare the two programs under load as above before the switch.
4. Change the versions and checksums in `src/ssh/endpoint_release.rs`.
