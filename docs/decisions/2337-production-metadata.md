# 2337 — Resolve production scene and take per field

Status: Decided

Sony professional XML sidecars already supply production metadata. Editorial exports may carry the same scene and take identifiers in embedded XMP Dynamic Media. The metadata writer uses Sony XML when a field is present and falls back to XMP for each missing identifier. Scene and take remain text so leading zeros and alphanumeric identifiers survive indexing, storage, and display.

The existing detail RPC carries all five production fields. Each client shows them in a Production group. iOS loads the group from the detail RPC when the selected video or catalog revision changes, keeping the grid summary payload unchanged.

The parser uses the exact local names `scene` and `takeNumber`. Reel (`tapeName`), shot (`shotName`), director, and camera operator remain unstored. Existing catalog entries gain XMP scene and take on metadata refresh.
