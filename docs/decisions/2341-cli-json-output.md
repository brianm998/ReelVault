# 2341 — Preserve SQLite metadata values in CLI JSON

The `meta --json` command reads column names from the live SQLite metadata
schema so columns added by migrations appear in the output. A left join keeps
all metadata keys present when a video has no metadata row. SQL NULL maps to
JSON `null`, text stays a string, and BLOBs become byte arrays.

JSON numbers can represent finite SQLite REAL values. If SQLite returns an
infinite REAL, the command exits nonzero and identifies the column on stderr.
The CLI builds the complete payload before writing to stdout, so a failed
conversion produces no partial document.
