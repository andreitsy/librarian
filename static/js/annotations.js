// Saves the highlights, drawings and text made in the viewer. They go into Librarian's own copy of
// the PDF, never into the library.
(function () {
    "use strict";

    const shell = document.getElementById("reader-shell");
    const button = document.getElementById("save-btn");
    const conflict = document.getElementById("conflict-notice");
    if (!shell || !button || !conflict) return;

    const CHECK_EVERY_MS = 1500;
    const RETRY_AFTER_MS = 15000;
    const MAX_PAUSE_MS = 60000;
    const ASK_AGAIN_AFTER_MS = 5000;
    const bookApi = `${shell.dataset.basePath}/api/books/${shell.dataset.bookId}`;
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
    let askForVersionAt = Infinity; // when to check whether the server has a newer version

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
        if (!isBookOpen() || changes() === savedChanges) {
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
                nextSaveAt = Date.now() + RETRY_AFTER_MS;
            })
            .finally(() => {
                saving = null;
                render();
            });
        render();
        await saving;
    }

    async function upload() {
        const { length } = await pdf.getDownloadInfo(); // once all of the book is loaded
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
        conflict.hidden = otherVersion === null;
        button.hidden = !unsaved && !saving && !annotated;
        button.disabled = !unsaved || saving !== null || otherVersion !== null;
        button.classList.toggle("btn-primary", unsaved);
        if (saving) button.textContent = "Saving…";
        else if (unsaved) button.textContent = failure ? "Not saved, try again" : "Save";
        else button.textContent = "Saved ✓";
        button.title = failure
            ? `Could not save: ${failure}`
            : "Annotations are saved in Librarian's copy of this book. The original stays as it is.";
    }

    setInterval(() => {
        if (!isBookOpen() || saving) return;
        const current = changes();
        const settled = current === seenChanges;
        seenChanges = current;
        const due = settled && current !== savedChanges && Date.now() >= nextSaveAt;
        if (due && otherVersion === null) save();
        else render();
        reloadIfOutdated();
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
        pdf.annotationStorage.resetModified(); // or PDF.js asks whether to leave the page
        pdf = null;
        window.history.replaceState(null, "", `#page=${app.page}`);
        window.location.reload();
    }

    function canReload() {
        return isBookOpen() && !saving && !hasUnsavedChanges() && !window.hasUnsavedNotes();
    }

    async function reloadIfOutdated() {
        if (Date.now() < askForVersionAt || document.hidden || !canReload()) return;
        askForVersionAt = Infinity;
        const current = await fetch(`${bookApi}/pdf-version`)
            .then((response) => (response.ok ? response.json() : null))
            .catch(() => null);
        // A phone that wakes up isn't connected at once.
        if (!current) askForVersionAt = Date.now() + ASK_AGAIN_AFTER_MS;
        else if (current.version && current.version !== version && canReload()) reload();
    }

    /** Another device may have annotated the book while this page was not in use. */
    function checkVersion() {
        askForVersionAt = 0;
        reloadIfOutdated();
    }

    button.addEventListener("click", saveNow);
    window.addEventListener("keydown", saveOnShortcut, true);

    document.getElementById("conflict-reload").addEventListener("click", reload);
    document.getElementById("conflict-keep").addEventListener("click", () => {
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
