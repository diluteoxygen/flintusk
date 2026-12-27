# Linux package file manifest

Proposed CLI-only payload. No package has been built, installed or tested.
Paths below are relative to the Debian staging root or to an AppDir. Only
the maintainer's eventual release build is executable, not the source files.

| Source | Staged path | Mode | Purpose |
| --- | --- | --- | --- |
| Maintainer-built `target/release/flintusk` | `usr/bin/flintusk` | 0755 | Unprivileged CLI |
| `README.md` | `usr/share/doc/flintusk/README.md` | 0644 | Usage and limits |
| `LICENSE-MIT` | `usr/share/doc/flintusk/LICENSE-MIT` | 0644 | MIT terms |
| `LICENSE-APACHE` | `usr/share/doc/flintusk/LICENSE-APACHE` | 0644 | Apache terms |
| `docs/media-checklist.md` | `usr/share/doc/flintusk/docs/media-checklist.md` | 0644 | Manual acceptance |
| `docs/windows-media.md` | `usr/share/doc/flintusk/docs/windows-media.md` | Windows media guide |
| `docs/benchmarks.md` | `usr/share/doc/flintusk/docs/benchmarks.md` | Performance results |
| `docs/linux-package.md` | `usr/share/doc/flintusk/docs/linux-package.md` | 0644 | Package contents |

Do not install a service, privileged helper, policy override, device rule,
sample ISO or prebuilt image. The regular-file operations need no system bus.
The existing Linux `list` command separately uses UDisks2 on the system bus
and sysfs; missing access must not turn refused targets into eligible ones.

Before distribution, review linked runtime libraries, dependency licenses
and notices, target architecture and minimum runtime. Debian control files,
copyright aggregation and changelog are not provided. An AppImage would
also need a reviewed `AppRun`, desktop entry, original icon and runtime
compatibility checks. Those files and release/signing steps are pending;
this manifest is not a package or a release procedure.
