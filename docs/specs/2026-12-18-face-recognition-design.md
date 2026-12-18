# phototag face recognition: name the people in photos

Status: draft for review, 2026-12-18.

## Goal

Tag photos with the names of the people in them, the same way phototag tags them with
keywords: the names go into each file's own metadata, so any photo tool can use them.

- You name a person once, from a group of their faces. phototag then names that person in
  every photo where it is confident, and asks you about the borderline ones.
- Every name goes in as a keyword (in a `People` hierarchy) and as a standard face region:
  a box around the face carrying the person's name. digiKam, Lightroom and Immich can read
  these regions, so they know which face is whom.
- Everything runs locally, on the CPU, in under a second per photo. No GPU, no LLM, no cloud.

**Not in scope:** guessing names nobody has given; age, emotion or other face attributes;
recognising pets.

## Shape

```
phototag-watch ──POST /faces (image bytes)──▶ phototag-server
   │                                           ├─ YuNet: find faces (box, 5 landmarks, score)
   │◀── [{box, landmarks, score, embedding}] ──┤─ align each face to 112×112
   │                                           └─ SFace: 128-number embedding per face
   ├─ SQLite: faces, people, groups
   ├─ match against named people → name, or ask you
   └─ exiftool: write keyword + face region into the file
```

- **`phototag-server` gets `POST /faces`.** Like `/tag` and `/transcribe` it is stateless: image
  bytes in, faces out, nothing written to disk. It runs two small ONNX models with `tract-onnx`,
  which the server already uses for YAMNet.
- **`phototag-watch` does everything else:** it keeps the faces in the index, matches and groups
  them, runs the People pages, and writes names into the files.
- **The face pass is separate from LLM tagging.** It has its own queue and isn't held back by
  quiet hours, because it doesn't use the GPU. It can still be paused on its own.

## Models

| Job | Model | Size | Licence | CPU time (measured) |
|---|---|---|---|---|
| Detection | OpenCV Zoo **YuNet** (`face_detection_yunet_2023mar`) | 0.2 MB | MIT | 27 ms per 640×640 image |
| Embedding | OpenCV Zoo **SFace** (`face_recognition_sface_2021dec`) | 37 MB | Apache-2.0 | 20 ms per face |

The times are for the models alone, in a release build. A whole `/faces` call on a library photo
takes about 0.7 s (median of 94), mostly decoding and downscaling it and looking for faces at
1600 px.

- **InsightFace's models are not used.** They are more accurate, but their licence allows only
  non-commercial research, so a public repo can't ship them.
- **The models are compiled into `phototag-server`,** as YAMNet is, so deploying stays one binary.
  SFace is converted to fp16 (24 MB), which leaves its embeddings unchanged (cosine ≥ 0.9999).

### Pipeline (server)

1. **Decode and orient.** Decode the image and apply its EXIF orientation, so faces are upright.
2. **Detect.** Letterbox the image to 640×640 and run YuNet. Decode its three strides (8/16/32)
   into boxes, landmarks and scores, then apply non-maximum suppression. Keep faces with a
   score of at least 0.8 and a short side of at least 40 px in the original image.
   Smaller faces are mostly background people, and their embeddings aren't reliable.
3. **Align.** Map each face's five landmarks onto the standard 112×112 template with a
   similarity transform (Umeyama), then warp the crop.
4. **Embed.** Run SFace and L2-normalise the output.
5. **Respond.** Return each face's box and landmarks, normalised to 0–1 in the displayed,
   oriented image, plus its score and embedding, and a `model` string
   (`yunet-2023mar+sface-2021dec`) so stored embeddings can be invalidated if the models change.

## Index (SQLite)

```
faces    (id, file_id → files, x, y, w, h, score, embedding BLOB, model,
          person_id → people NULL, source, group_id NULL, crop_path)
people   (id, name UNIQUE)
groups   (id)                               -- unnamed clusters, rebuilt freely
```

`source` is one of:
- `file`: the name came from a region already in the file;
- `user`: you named or confirmed it;
- `auto`: a confident match;
- `suggested`: a borderline match waiting for review;
- NULL: unknown.

### Source of truth

- **Names live in the files, as today's keywords do.** The index is a cache. Rebuilding it
  re-detects faces and reads the named regions back from the files, then matches each region to
  a detected face by overlap, which restores the named examples. Losing the index costs a rescan
  (around 8 h for 40k photos at 0.7 s each, one at a time) and the unnamed groups, not any names.
- **A photo counts as scanned in the index only.** No marker goes into the file. That keeps the
  face pass from rewriting all 40k photos, so they don't all get a new modification time and get
  copied again by backups. A file is written only when a name is added to it.

## Matching

- **Compare each new face against every face named by a person,** not against one average per
  person, and not against faces matched automatically, so that one mistake can't breed more.
  Children change a lot, and nearest-neighbour matching copes with that better than an
  average does. The score is cosine similarity.
  - **Auto:** best ≥ `auto_threshold` (start 0.55, from the spike), and the best person beats the
    runner-up person by ≥ 0.05. The name gets written.
  - **Suggest:** best ≥ `suggest_threshold` (start 0.363, OpenCV's published SFace
    threshold). The face goes on the review list.
  - **Otherwise unknown.** The face joins the nearest unnamed group if it's close enough,
    otherwise it starts a new one.

  The starting values are guesses. They get tuned on a real sample (see "Plan") and are
  settings in the UI.
- **Speed is not a problem.** 100k faces × 128 floats is 51 MB. A brute-force dot product over
  them takes milliseconds, so no vector database is needed.
- **When you name, confirm or correct a face,** it becomes a named example. Then the pending
  and unknown faces get re-matched, and that may name more of them automatically.
- **Groups are built incrementally:** each face joins the closest group if it's above the
  suggest threshold, otherwise it starts a new group. A "re-group" button rebuilds them all.

## Writing names into files

Writes use the same path as keyword edits: the shared lock, read-modify-write of the file
first, then the index once the write has succeeded. Writes add, never take away: regions or
keywords that are already there, including ones written by other tools, are kept.

- **Face region:** `XMP-mwg-rs:RegionInfo` gets a region with `Type=Face`, `Name=Anna`, an
  `Area` (centre x/y, w/h, unit `normalized`) and `AppliedToDimensions`. If a region already
  overlaps the face (IoU ≥ 0.3), it's updated rather than a second one added.
  - Positions are relative to the image **as stored**, before EXIF rotation: both Immich and
    digiKam read them that way (checked in their sources).
  - A name nobody has confirmed gets the region description `phototag: matched automatically`.
    Without it, rebuilding the index would turn phototag's own guesses into examples.
- **Keywords:** following what Lightroom and digiKam do:
  - `XMP-lr:HierarchicalSubject` gets `People|Anna`;
  - `XMP-digiKam:TagsList` gets `People/Anna`;
  - `XMP-dc:Subject` / `IPTC:Keywords` get `Anna`.

  The flat keyword makes plain keyword search work, and apps that understand hierarchies show
  a People tree. In the index the keyword's source is `face`.
- **Corrections:**
  - **"That's Beth, not Anna":** the region is renamed and the Anna keywords come off, unless
    another face in the photo is still Anna.
  - **"Not Anna, and I don't know who":** the region keeps its box but loses its name, and
    `phototag:rejected:People/Anna` is written. `merge_keywords` already honours that marker,
    and matching does too: it won't name Anna in that photo again. If Anna really is in the
    photo, naming her face by hand overrides it.
  - **"Not a face" / "ignore this person":** the face is marked ignored in the index, and its
    region, if any, loses its name.
  - **The plain keyword** only comes off if phototag added it.
- **Changes made by another program win:** a renamed region renames the face, and a region taken
  out counts as "not this person". If the photo has lost all of phototag's metadata, it was
  probably exported over, and the names go in again.
- **Regions for a photo of another shape** (`AppliedToDimensions` doesn't fit: it was cropped by a
  program that left them alone) are in the wrong places. They're not read, and are dropped when
  phototag writes its own; names in them stay as plain keywords.
- **A file that changed since it was read** is read again before anything is written to it.
- **Regions already in the files** are read during the scan and become named examples
  (`source=file`). Photos already tagged in digiKam, Picasa or Lightroom start the gallery off
  for free.

## Pages

- **People:** named people with a face count and a representative crop, then unnamed groups,
  largest first. Each group shows its crops, and you can name it (with autocomplete), merge it
  with another group or person, remove stray faces from it, or ignore it (strangers in the
  background).
- **Person:** all of that person's faces, newest first. Remove wrong ones, or rename the person.
  A rename rewrites the affected files and is shown as a job with progress.
- **Review:** suggested matches, one face at a time, with the suggested person's closest
  examples beside it. Yes / No / someone else, with keyboard shortcuts.
- **Photo page:** face boxes drawn over the image with their names. Click a box to fix it. You
  can also draw a box for a face that was missed.
- **Status:** face-pass progress (scanned / total, faces found, pending review), with its own
  pause and resume.

## Configuration

- **`[faces]` in the TOML:**
  - `enabled` (default false: the first pass is long, and embeddings are biometric data);
  - `auto_threshold`, `suggest_threshold`;
  - `min_face_px`;
  - `people_root` (default `People`).
- **The thresholds can also be set from the UI,** like the other overrides.
- **Server:** nothing to set.

## Privacy

Face embeddings are biometric data. They stay in the local index and are never sent anywhere.
Deleting a person should delete their embeddings (not built yet). The README says how to delete
them all.

## Testing

- **Server:**
  - YuNet output decoding and NMS, against a recorded output tensor;
  - Umeyama alignment against known landmark sets;
  - an end-to-end `/faces` call on a small CC0 test photo with a known number of faces.
- **Watch:**
  - matching and thresholds, using synthetic embeddings;
  - group building and re-grouping;
  - MWG region and hierarchical-keyword round trips through exiftool, including regions
    written by other tools and the IoU update;
  - correction and rejection rules;
  - index rebuild restoring named faces from the files.
- **Web:** the name, merge, review and correct flows, like the existing tests/web.rs.

## Spike results (2026-12-18)

The spike ran OpenCV's reference YuNet/SFace on 750 random photos spanning many years,
with images downscaled to 1600 px and faces of at least 40 px kept.

- **Detection:** 880 faces, in 0.13 s per photo including the network read, on the CPU.
- **Grouping** (average linkage, similarity ≥ 0.40): 47 groups of 3 or more faces.
  - **The adult groups were clean.**
  - **Children are split by age:** one person's faces can land in many groups.
  - **A few small groups mixed people** who look alike.
  - **Labelling:** 303 faces were named.
- **Matching** (leave-one-out, ignoring faces from the same folder so near-duplicates from the
  same event can't help): the nearest named person was right for **291 of 294 faces**. Children's
  faces still matched correctly with a 3-year gap to the closest example (26 of 27). The
  errors were people who look alike, taken for each other at 0.52.
  - **auto ≥ 0.50:** 279 auto-named, 1 wrong.
  - **auto ≥ 0.55:** 265 auto-named, 0 wrong, 25 left to suggest.
  - **auto ≥ 0.60:** 225 auto-named, 65 left to suggest.

  The starting values are therefore **auto 0.55 + margin 0.05** and **suggest 0.363**.
- **Caveat:** the labelled faces came from the groups, so they're the easier faces. Of the 577
  unlabelled faces, only 12 cleared the auto threshold, 219 were suggestions and 346 were left
  unknown. Real accuracy on hard faces will show up in the Review UI's yes/no counts, so record
  them.
- **Groups need splitting as well as merging.** The UI's group view has to let you name single
  faces within a group, not just the whole group, because people who look alike get
  mixed.

## Labelling interactions

Anywhere a face or a selection of faces is shown, you can:
- **Name it:** a picker of known people, most-used first, with type-ahead; typing a new name
  creates that person.
- **Clear the name:** "not this person".
- **Ignore it:** "not a face" or "a stranger".

The selection can be one face, several faces picked with shift/ctrl-click, or a whole group.
Every action re-matches the pending faces, so naming a few faces usually names more of them
automatically.

## Plan

1. ~~**Quality spike (no UI)**~~: done, see "Spike results".
2. ~~Server `/faces` and its model packaging.~~ Done.
3. ~~The index tables, the face pass and matching.~~ Done, except for its pause and resume, which
   came with the UI.
4. ~~Writing to files and importing existing regions.~~ Done.
5. ~~The People, Review and Photo-page UI.~~ Done, except for drawing a box around a missed face
   and deleting a person along with their embeddings.

## Open questions

- **HEIC files.** Detection needs the decoded pixels. The server's `image` crate doesn't
  decode HEIC, so either the watch sends its existing JPEG thumbnail or preview (good enough
  for faces of 40 px and up), or HEIC is skipped in the first version.
