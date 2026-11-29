# Security and correctness qualification

| Check | Result and scope |
|---|---|
| Browser build graph | Frozen npm scan flagged 8 advisory-bearing dependency entries, including 2 critical. Updated Vite and Vitest, reconciled both manifest and lockfile, retained original evergreen compile targets, typed two mocks and refreshed generated migration inventory. The final resolved graph has zero npm advisories at scan time. Keep the build/test requirement separate from the packaged browser runtime. |
| Rust dependency advisories | The Bridge lockfile reported zero vulnerabilities and warnings with RustSec database ea5dfbd1213db9152043a034f2838f9cbf7a2585. The existing manager lockfile reported zero vulnerabilities and the unmaintained chrono advisory RUSTSEC-2026-0543. That manager source and artifact are excluded from this draft, and manager security remains part of the eventual deployment review. |
| Lints | Clippy with correctness and suspicious denied originally reported inferred Codec2 FFI casts and duplicated native fixture modules. Explicit signatures and shared fixtures resolved them. The existing broader warnings and global formatting debt remain visible. |
| P2 C ingress | 250,000 libFuzzer inputs under ASan/UBSan exercised real general, DDC, DUC and high priority parsers. Golden vector tests and controller lease verified boundaries and duplicate or stale packets. GCC sanitizers and non-PIE Clang sanitizer sets passed. Initial PIE Clang status-loop segmentation lacked an ASan diagnosis. |
| TCI and Bridge P2 parsers | 25,000 deterministic mutated packets and boundary lengths exercise real source parsers. Native regression covers malformed upgrade, oversized WebSocket frames, handshake deadline and connection slots, write/backlog bounds, viewer authority, invalid TX values, overflow and sequence handling. This is bounded parser coverage. |
| IQ replay and private diagnostics | Unix socket in 0700 Bridge-owned directory, socket 0600, bounded private replay requests, source read confined to the ring. Trace is opt-in from service environment and contains bounded event metadata. The draft excludes on-air IQ and private test artifacts. Public gateway route and auth integration need independent validation. |
| Driver | Fresh warning build and CPU-side fixtures, including isolated KASAN and lockdep, cover mocked page and SG lifetime, IRQ and poll worker ordering. Hardware visibility and retirement are separate release blockers. |
| Service and ownership | Offline install/update/restore tests use temporary staging roots, fake services and constrained ownership. Tests cover corruption, boot and identity mismatch, guarded admission and crash quarantine. |
| Independent sign-off | Distinct maintainer review and production ingress/privilege audit remain open. No scope waiver follows from the short RF-inhibited deployment evidence. |

- [RustSec advisory database](https://rustsec.org/)
- [Chrono maintenance advisory](https://rustsec.org/advisories/RUSTSEC-2026-0543.html)
- [Upstream Codec2 API declarations](https://raw.githubusercontent.com/drowe67/codec2/main/src/freedv_api.h)

The reviewed C and Rust fuzzing used local offline parsers. The kernel guests used no NIC or host device passthrough. The release session performed no operations against the G2.
