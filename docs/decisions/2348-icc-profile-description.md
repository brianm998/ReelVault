# 2348 — Read embedded ICC profile descriptions

ReelVault reads the ICC description from the first video track's sample entries in MP4 and MOV files. The reader seeks across unrelated boxes and bounds reads by their enclosing box, profile, or tag. An invalid or missing description leaves the catalog field empty. The QuickTime keyed-metadata reader keeps its existing traversal.

The description is optional detail metadata. All four clients show it when available, and iOS uses the existing detail request tied to the selected clip and catalog revision. ffprobe supplies parametric color data, and the ICC name does not affect dynamic-range classification. ICC gamut, white point, transfer curves, and MXF profile extraction are outside the description reader's scope.
