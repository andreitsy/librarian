// Saves the highlights, drawings and text made in the viewer. They go into Librarian's own copy of
// the PDF, never into the library.
(function () {
    "use strict";

    const shell = document.getElementById("reader-shell");
    const button = document.getElementById("save-btn");
    const conflict = document.getElementById("conflict-notice");
    const keepButton = document.getElementById("conflict-keep");
    if (!shell || !button || !conflict) return;

    const CHECK_EVERY_MS = 1500;
    const RETRY_AFTER_MS = 15000;
    const MAX_PAUSE_MS = 60000;
    const ASK_AGAIN_AFTER_MS = 5000;
    // Browsers cap a single Uint8Array (which PDF.js builds in saveDocument()) at ~2 GiB.
    const BROWSER_SAVE_LIMIT_BYTES = 2 * 1024 * 1024 * 1024;
    const bookApi = `${shell.dataset.basePath}/api/books/${shell.dataset.bookId}`;
    const bookUuid = shell.dataset.bookUuid || "";
    const largePdfNotice = document.getElementById("large-pdf-notice");
    const tab = String(Math.random()); // so that the server knows this tab's own saves

    let app = null; // the PDF.js viewer
    let editor = null; // its annotation editor
    let pdf = null; // the book, as opened in the viewer
    let formEdited = false;

    let version = shell.dataset.pdfVersion; // what the server has, as far as this page knows
    let annotated = shell.dataset.annotated === "true";
    let savedChanges = ""; // the changes that are part of that version
    let needsWholeFile = false; // whether that version starts differently than the file opened here
    let seenChanges = ""; // the changes at the last check
    let saving = null; // the save that is running
    let savesSent = 0;
    let nextSaveAt = 0;
    let failure = "";
    let otherVersion = null; // set while the user has to decide between two versions
    let wrongBook = false; // set if the Calibre ID now belongs to a different book
    let tooLarge = Number(shell.dataset.pdfSize || "0") >= BROWSER_SAVE_LIMIT_BYTES;
    let incomplete = false; // whether the rest of the book can't be loaded any more
    let askForVersionAt = Infinity; // when to check whether the server has a newer version

    // The server has lost the opened version before all of it was loaded.
    const loadingFailed = new Promise((_, reject) => {
        const error = new Error("the book was changed before all of it was loaded");
        document.addEventListener("bookgone", () => reject(error));
    });
    loadingFailed.catch(() => {
        incomplete = true;
        keepButton.hidden = true;
        document.getElementById("conflict-incomplete").hidden = false;
        checkVersion();
    });

    // PDF.js announces itself before it opens the book.
    document.addEventListener("webviewerloaded", (event) => {
        const viewer = event.detail.source;
        app = viewer.PDFViewerApplication;
        app.initializedPromise.then(() => {
            app.eventBus.on("annotationeditoruimanager", (e) => {
                editor = e.uiManager;
            });
            app.eventBus.on("pagesinit", () => {
                // The viewer can also open other files, for example one that is dropped on it.
                if (app.url.startsWith(shell.dataset.rawPdfUrl)) pdf = app.pdfDocument;
            });
            const saveToDisk = app.save;
            app.save = () => (isBookOpen() ? saveNow() : saveToDisk.call(app));
        });
        viewer.addEventListener("keydown", saveOnShortcut, true);
        viewer.addEventListener("focus", checkVersion);
        viewer.addEventListener("input", (e) => {
            if (e.target.closest(".annotationLayer")) formEdited = true;
        });
    });

    function isBookOpen() {
        return pdf !== null && app.pdfDocument === pdf;
    }

    /** Everything that was added or changed since the book was opened, as text that can be compared. */
    function changes() {
        const items = Object.entries(pdf.annotationStorage.getAll() || {})
            // Whatever is not an editor is a form field. PDF.js also lists those nobody has touched.
            .map(([id, item]) => [id, item.serialize ? item.serialize(false, null) : formEdited && item])
            .filter(([, item]) => item);
        const comparable = (key, value) => {
            // PDF.js links an annotation to the text next to it, a moment after it was made.
            if (key === "structTreeParentId") return undefined;
            // Positions shift by a hair when a page is drawn at another size.
            return typeof value === "number" ? Math.round(value * 100) / 100 : value;
        };
        return items.length ? JSON.stringify(items, comparable) : "";
    }

    /** Whether there is an open text box or an unfinished drawing. PDF.js can't save those yet. */
    function isEditing() {
        const box = editor && editor.getActive();
        const typing = box && box.isInEditMode() && !box.isEmpty();
        return typing || app.pdfViewer.viewer.classList.contains("noUserSelect");
    }

    function hasUnsavedChanges() {
        return isBookOpen() && (changes() !== savedChanges || isEditing());
    }

    /** Save everything, including what is being worked on. */
    function saveNow() {
        if (editor) editor.unselectAll();
        return save();
    }

    async function save() {
        while (saving) await saving;
        if (!isBookOpen() || tooLarge || changes() === savedChanges) {
            render();
            return;
        }
        saving = upload()
            .then(() => {
                failure = "";
            })
            .catch((error) => {
                failure = error.message;
                savedChanges = null; // unknown: perhaps only the answer was lost
                if (error.tooLarge || isOutOfMemory(error)) {
                    tooLarge = true;
                } else {
                    nextSaveAt = Date.now() + RETRY_AFTER_MS;
                }
            })
            .finally(() => {
                saving = null;
                render();
            });
        render();
        await saving;
    }

    /**
     * Whether the browser could not allocate the PDF. The error comes from the viewer's frame, so it is
     * no `RangeError` of this page, or from its worker, where PDF.js wraps it and only keeps the text.
     */
    function isOutOfMemory(error) {
        const text = `${error.name}: ${error.message} ${error.details || ""}`;
        return /RangeError|out of memory|allocation size overflow/i.test(text) && !/call stack/i.test(text);
    }

    async function upload() {
        // Once all of the book is loaded
        const { length } = await Promise.race([pdf.getDownloadInfo(), loadingFailed]);
        const startedAt = performance.now();
        const included = changes();
        const bytes = await pdf.saveDocument();
        // PDF.js keeps the file as it was opened and adds the changes at its end. Send only those, if
        // the server has the rest.
        const offset = needsWholeFile ? 0 : length;
        const query = new URLSearchParams({
            base: version,
            offset,
            source: shell.dataset.pdfSource,
            uuid: bookUuid,
            tab,
            number: ++savesSent,
        });
        const response = await fetch(`${bookApi}/annotated.pdf?${query}`, {
            method: "PUT",
            headers: { "Content-Type": "application/pdf" },
            body: bytes.subarray(offset),
        });

        if (response.status === 409) {
            const current = await response.json();
            if (current.uuid !== undefined && current.uuid !== bookUuid) {
                wrongBook = true;
                keepButton.hidden = true;
                document.getElementById("conflict-wrong-book").hidden = false;
                return;
            }
            const replaced = current.source && current.source !== shell.dataset.pdfSource;
            if (annotated || current.annotated || replaced) {
                otherVersion = current.version;
                return;
            }
            // Nobody's work is at stake: the book was only moved or converted again.
            version = current.version;
            needsWholeFile = true;
            await upload();
            return;
        }
        if (response.status === 413) {
            const err = new Error(await response.text());
            err.tooLarge = true;
            throw err;
        }
        if (!response.ok) throw new Error(await response.text());

        const current = await response.json();
        version = current.version;
        annotated = current.annotated;
        savedChanges = included;
        needsWholeFile = false;
        // Very large books take a while, so save them less often.
        const pause = 10 * (performance.now() - startedAt);
        nextSaveAt = Date.now() + Math.min(pause, MAX_PAUSE_MS);
    }

    function render() {
        const unsaved = hasUnsavedChanges();
        const stuck = otherVersion !== null || incomplete || wrongBook || tooLarge;
        if (largePdfNotice) largePdfNotice.hidden = !tooLarge;
        conflict.hidden = otherVersion === null && !wrongBook && !(incomplete && unsaved);
        button.hidden = !unsaved && !saving && !annotated;
        button.disabled = !unsaved || saving !== null || stuck;
        button.classList.toggle("btn-primary", unsaved && !tooLarge);
        if (saving) button.textContent = "Saving…";
        else if (tooLarge && unsaved) button.textContent = "Too large to save";
        else if (unsaved) button.textContent = failure ? "Not saved, try again" : "Save";
        else button.textContent = "Saved ✓";
        button.title = tooLarge
            ? "This PDF is too large for saving annotations in the browser."
            : failure
              ? `Could not save: ${failure}`
              : "Annotations are saved in Librarian's copy of this book. The original stays as it is.";
    }

    setInterval(() => {
        reloadIfOutdated();
        if (!isBookOpen() || saving) return;
        const current = changes();
        const settled = current === seenChanges;
        seenChanges = current;
        const due = settled && current !== savedChanges && Date.now() >= nextSaveAt;
        if (due && otherVersion === null && !incomplete && !wrongBook && !tooLarge) save();
        else render();
    }, CHECK_EVERY_MS);

    function saveOnShortcut(event) {
        const isCtrlS = (event.ctrlKey || event.metaKey) && !event.altKey && !event.shiftKey;
        // Unlike `key`, the key code of S is the same on a Cyrillic keyboard.
        if (!isCtrlS || event.keyCode !== 83 || !isBookOpen()) return;
        event.preventDefault();
        event.stopImmediatePropagation();
        saveNow();
    }

    /** Open the version that the server has now, on the same page. */
    function reload() {
        if (pdf) {
            pdf.annotationStorage.resetModified(); // or PDF.js asks whether to leave the page
            pdf = null;
            window.history.replaceState(null, "", `#page=${app.page}`);
        }
        window.location.reload();
    }

    function canReload() {
        // The viewer can't even open the book if the wrong parts are missing.
        const isLost = incomplete && !app.pdfDocument;
        const inUse = saving || hasUnsavedChanges() || window.hasUnsavedNotes();
        return (isBookOpen() || isLost) && !inUse;
    }

    async function reloadIfOutdated() {
        if (Date.now() < askForVersionAt || document.hidden || !canReload()) return;
        askForVersionAt = Infinity;
        const current = await fetch(`${bookApi}/pdf-version`)
            .then((response) => (response.ok ? response.json() : null))
            .catch(() => null);
        // A phone that wakes up isn't connected at once.
        if (!current) askForVersionAt = Date.now() + ASK_AGAIN_AFTER_MS;
        // Without a version, the book has to be converted again. That can wait if it is all here.
        else if (
            ((current.uuid !== undefined && current.uuid !== bookUuid) ||
                (current.version !== version && (current.version || incomplete))) &&
            canReload()
        ) reload();
    }

    /** Another device may have annotated the book while this page was not in use. */
    function checkVersion() {
        askForVersionAt = 0;
        reloadIfOutdated();
    }

    button.addEventListener("click", saveNow);
    window.addEventListener("keydown", saveOnShortcut, true);

    document.getElementById("conflict-reload").addEventListener("click", reload);
    keepButton.addEventListener("click", () => {
        version = otherVersion;
        savedChanges = null; // that version has none of them
        needsWholeFile = true;
        otherVersion = null;
        save();
    });

    // On phones, this may be the last chance to save.
    document.addEventListener("visibilitychange", () => {
        if (!document.hidden) checkVersion();
        else if (hasUnsavedChanges()) saveNow();
    });
    window.addEventListener("focus", checkVersion);
    window.addEventListener("online", () => {
        nextSaveAt = 0;
        checkVersion();
    });

    window.addEventListener("beforeunload", (event) => {
        if (!hasUnsavedChanges() && !saving) return;
        saveNow();
        event.preventDefault();
    });

    render();
})();
