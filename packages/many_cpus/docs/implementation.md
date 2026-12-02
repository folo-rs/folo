# many_cpus implementation

`many_cpus` is a thin published shell over `many_cpus_impl`, which holds the implementation and
carries a platform abstraction layer (see `docs/pal.md`) with one implementation per operating
system plus a fallback for systems we do not describe in detail. This document covers the parts
of that implementation whose reasoning is not evident from the code alone.

Each operating system answers the same questions in its own terms, and those answers differ
enough in shape that the reasoning behind an individual platform implementation belongs to that
platform's own document rather than here:

* [Linux](linux.md)

## Windows runtime selection

The Windows implementation probes the required CPU-set functions and multi-group NUMA topology
query when the real hardware singleton is initialized. The process caches the probe result and
chooses either the native Windows PAL or the existing fallback PAL before either implementation
enumerates topology. This keeps old Windows compatibility inside one binary and avoids
capability-dependent imports of CPU-set functions from the executable's import table. Repeated
hardware access reuses the selected platform and does not repeat availability checks.

The `ExplicitFallback` facade variant is compiled in tests and on every Windows build. Under Miri,
the PAL selection instead makes the fallback implementation the primary `Target`, so that
configuration also contains an unused `ExplicitFallback` variant. Keeping the broader guard avoids
conditional complexity in the facade without changing Miri selection: `PlatformFacade::target()`
still resolves to `Target`, which is already the fallback implementation.