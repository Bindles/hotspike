# Archived hot-reload measurements (2026-12-07)

These reports are superseded or rejected experiments. They are kept so the
historical numbers in `PORTABILITY.md` and `FEASIBILITY.md` can be traced; they
are **not** current results.

The current gate reports stay at the project root, two directories up:

- `measure-run-2026-12-07-final-20.txt` — default 20-reload gate.
- `measure-run-2026-12-07-final-100.txt` — 100-reload tail gate.
- `measure-short-2026-12-07-final.txt` — five-reload final smoke gate.

Archived here: the earlier 119-check `final-z` runs and 100-reload tail, earlier
opt0/opt1/opt-s finals (`final-r*`, `final-s-*`, `r*`, `tail`), checks-off
(`fast*`), opt2, codegen-unit sweeps, thin-LTO, opt-z 12/16-CGU probes, linker
A/B samples, and the earlier feature/watcher/solid runs. Their p50 values range
from 1.09 s (matching the final profile) to 4.44 s (thin LTO); do not use them
for the current gate.

Current counts and measurements live in `../../ASSESSMENT.md`.
