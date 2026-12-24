# Open Points

Left from a review of how annotations, notes and metadata are kept.

## Bugs

- **Outdated pages can undo newer work.**
  - Deleting a note also deletes what was added to it on another device. Send `seen`, as for changes, and refuse with `409`.
  - "Discard Annotations" on an old page also discards newer ones. Send the version of the copy.
  - If a field of the metadata was edited on two devices, the last one wins. Compare `shown_…` with the present value and show the form again.
  - After a reload, Firefox puts old text back into the forms, next to the new `seen`. Set `autocomplete="off"`.
- **"Saved" can come before the data is safe.**
  - A power cut can undo the last notes, bookmarks and metadata edits. Use `PRAGMA synchronous = FULL` in `src/state.rs`.
  - On a full disk, a failed last write of an annotated copy goes unnoticed. Call `flush()` before `sync_all()` in `save_copy`.
- **Data can end up with another book.** Much of it is stored under the book's Calibre number, which can come to mean another book, for example after a sync conflict in `metadata.db`.
  - Store the book's uuid with notes, bookmarks and favorites, and check it for the reading progress.
  - Make the uuid part of the key of metadata edits and annotated copies, and of the names of the copies. A copy that is moved aside is never found again now, and can be overwritten.
  - Send the uuid with each save of annotations, and refuse it for another book.
  - Existing data has to be migrated: numbered steps with `PRAGMA user_version`, and renaming `annotated/{id}.pdf`.

## Not finished

- **Writing annotations back into the library**, only on request and off by default. It must not be added before this is solved: if two devices annotate a book, the second write-back can destroy the annotations of the first. Keep the library's present PDF too, unless the annotated copy starts with all of it.

## To check

- Run the browser checks of annotations, notes and metadata again. After the latest fixes, only the situations they are about were tried in Firefox.
- DESIGN.md and CLAUDE.md don't mention yet that outlines of DjVu books are kept.
- A very large conversion (1,124 DjVu pages became 2.2 GB) may be too big for saving annotations.
