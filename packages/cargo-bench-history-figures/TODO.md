# Follow-up work

## MSRV 1.100: simplify optional glossary chapter suffixes

Use `str::trim_suffix(".md")` to derive chapter stems in
[`chapter_terms` and its glossary tests](src/figures/glossary.rs). Both currently strip the
suffix and fall back to the original chapter name. Keep `strip_suffix` in checks that
require a suffix rather than treating it as optional.
