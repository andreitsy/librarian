(function () {
    "use strict";

    const shell = document.getElementById("reader-shell");
    if (!shell) return;

    const basePath = shell.dataset.basePath || "";
    const bookId = Number(shell.dataset.bookId);
    const rawPdfUrl = shell.dataset.rawPdfUrl || "";
    const initialPageFromServer = Math.max(1, Number(shell.dataset.initialPage || "1"));
    const initialZoom = shell.dataset.initialZoom || "page-width";

    // A link such as /read/3#page=12 (a bookmark) takes priority over the saved page.
    const hashMatch = window.location.hash.match(/page=(\d+)/i);
    let currentPage = hashMatch ? Math.max(1, Number(hashMatch[1])) : initialPageFromServer;
    let totalPages = null;
    let currentZoom = initialZoom;
    let saveTimer = null;
    let lastSavedKey = "";

    const frame = document.getElementById("pdfjs-frame");
    const statusEl = document.getElementById("reader-page-status");
    const rawPdfLink = document.getElementById("raw-pdf-link");
    const drawer = document.getElementById("bookmarks-drawer");
    const toggleBtn = document.getElementById("bookmarks-toggle-btn");
    const closeBtn = document.getElementById("bookmarks-close-btn");
    const bmForm = document.getElementById("bookmark-form");
    const bmInput = document.getElementById("bookmark-label-input");
    const bmList = document.getElementById("bookmarks-list");

    const FILTER_STORAGE_KEY = "librarian-pdf-filter";
    let activeFilterMode = localStorage.getItem(FILTER_STORAGE_KEY) || "normal";

    function updateHeaderUI() {
        if (statusEl) {
            statusEl.textContent = totalPages
                ? `p. ${currentPage} / ${totalPages}`
                : `p. ${currentPage}`;
        }
        if (rawPdfLink && rawPdfUrl) {
            rawPdfLink.href = `${rawPdfUrl}#page=${currentPage}`;
        }
    }

    function buildProgressPayload() {
        return {
            current_page: currentPage,
            total_pages: totalPages,
            zoom: String(currentZoom || "page-width"),
        };
    }

    function flushProgress(useKeepalive) {
        const payload = buildProgressPayload();
        const key = JSON.stringify(payload);
        if (key === lastSavedKey) return;
        lastSavedKey = key;

        const url = `${basePath}/api/books/${bookId}/progress`;
        if (useKeepalive && navigator.sendBeacon) {
            try {
                const blob = new Blob([key], { type: "application/json" });
                navigator.sendBeacon(url, blob);
                return;
            } catch (_) {
                // fall through to fetch
            }
        }
        fetch(url, {
            method: "PUT",
            headers: { "Content-Type": "application/json" },
            body: key,
            keepalive: !!useKeepalive,
        }).catch(() => {
            lastSavedKey = "";
        });
    }

    function scheduleSave() {
        updateHeaderUI();
        if (saveTimer) clearTimeout(saveTimer);
        saveTimer = setTimeout(() => flushProgress(false), 600);
    }

    function getPdfApp() {
        try {
            return frame && frame.contentWindow && frame.contentWindow.PDFViewerApplication;
        } catch (_) {
            return null;
        }
    }

    function applyPdfVisualFilter(mode) {
        activeFilterMode = mode;
        localStorage.setItem(FILTER_STORAGE_KEY, mode);
        document.querySelectorAll(".filter-mode-btn").forEach((btn) => {
            btn.classList.toggle("active", btn.dataset.mode === mode);
        });

        try {
            const doc = frame && frame.contentDocument;
            if (!doc || !doc.head) return;
            let style = doc.getElementById("librarian-reader-filter");
            if (!style) {
                style = doc.createElement("style");
                style.id = "librarian-reader-filter";
                doc.head.appendChild(style);
            }
            if (mode === "night") {
                style.textContent =
                    "#viewerContainer .page { filter: invert(0.90) hue-rotate(180deg) contrast(0.95); } " +
                    "#viewerContainer { background-color: #16181d !important; }";
            } else if (mode === "sepia") {
                style.textContent =
                    "#viewerContainer .page { filter: sepia(0.32) brightness(0.95) contrast(0.96); } " +
                    "#viewerContainer { background-color: #2b261e !important; }";
            } else {
                style.textContent = "";
            }
        } catch (_) {
            // ignore if frame not yet loaded
        }
    }

    document.querySelectorAll(".filter-mode-btn").forEach((btn) => {
        btn.addEventListener("click", () => applyPdfVisualFilter(btn.dataset.mode || "normal"));
    });
    applyPdfVisualFilter(activeFilterMode);

    // PDF.js announces itself before it opens the book.
    document.addEventListener("webviewerloaded", (event) => {
        const app = event.detail.source.PDFViewerApplication;
        applyPdfVisualFilter(activeFilterMode);

        app.initializedPromise.then(() => {
            const bus = app.eventBus;

            // Not part of the URL: given a zoom there, PDF.js opens cropped pages below their top.
            const setZoom = () => {
                app.pdfViewer.currentScaleValue = initialZoom;
            };
            bus.on("pagesinit", setZoom, { once: true });

            const syncFromViewer = () => {
                if (app.pagesCount && app.pagesCount > 0) {
                    totalPages = app.pagesCount;
                }
                if (app.page && app.page > 0) {
                    currentPage = app.page;
                }
                if (app.pdfViewer && app.pdfViewer.currentScaleValue) {
                    currentZoom = app.pdfViewer.currentScaleValue;
                }
                scheduleSave();
            };

            bus.on("pagesloaded", () => {
                // The book may have become shorter since the page was saved.
                if (currentPage > app.pagesCount) {
                    app.page = app.pagesCount;
                }
                syncFromViewer();
            });

            bus.on("pagechanging", (evt) => {
                if (evt && evt.pageNumber) {
                    currentPage = evt.pageNumber;
                }
                if (app.pagesCount && app.pagesCount > 0) {
                    totalPages = app.pagesCount;
                }
                scheduleSave();
            });

            bus.on("scalechanging", (evt) => {
                if (evt && evt.presetValue) {
                    currentZoom = evt.presetValue;
                } else if (evt && evt.scale) {
                    currentZoom = Number(evt.scale).toFixed(2);
                }
                scheduleSave();
            });
        });
    });

    if (frame) {
        // Load the viewer on the right page from the start. A jump afterwards can be undone: the
        // viewer returns to the page in its own URL while it lays out the document.
        frame.src = `${frame.dataset.src}#page=${currentPage}`;
    }

    window.addEventListener("pagehide", () => flushProgress(true));
    document.addEventListener("visibilitychange", () => {
        if (document.visibilityState === "hidden") flushProgress(true);
    });

    // Bookmarks drawer & CRUD
    function updateBookmarkCount() {
        if (toggleBtn && bmList) {
            toggleBtn.textContent = `Bookmarks (${bmList.querySelectorAll("li").length})`;
        }
    }

    function jumpToPage(page) {
        currentPage = Math.max(1, Number(page));
        const app = getPdfApp();
        if (app && app.pdfViewer) {
            app.page = currentPage;
        } else if (frame && rawPdfUrl) {
            frame.src = `${rawPdfUrl}#page=${currentPage}`;
        }
        updateHeaderUI();
    }

    if (toggleBtn && drawer) {
        toggleBtn.addEventListener("click", () => {
            drawer.hidden = !drawer.hidden;
            if (!drawer.hidden && bmInput) bmInput.focus();
        });
    }
    if (closeBtn && drawer) {
        closeBtn.addEventListener("click", () => {
            drawer.hidden = true;
        });
    }

    if (bmList) {
        bmList.addEventListener("click", (e) => {
            const jump = e.target.closest(".bm-jump");
            if (jump) {
                jumpToPage(jump.dataset.page);
                return;
            }
            const del = e.target.closest(".bm-del");
            if (del) {
                const id = del.dataset.bookmarkId;
                fetch(`${basePath}/api/bookmarks/${id}`, { method: "DELETE" }).then((res) => {
                    if (res.ok) {
                        const li = del.closest("li");
                        if (li) li.remove();
                        updateBookmarkCount();
                    }
                });
            }
        });
    }

    if (bmForm) {
        bmForm.addEventListener("submit", (e) => {
            e.preventDefault();
            const label = bmInput ? bmInput.value.trim() : "";
            fetch(`${basePath}/api/books/${bookId}/bookmarks`, {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({ page: currentPage, label }),
            })
                .then((res) => (res.ok ? res.json() : null))
                .then((bm) => {
                    if (!bm || !bmList) return;
                    const li = document.createElement("li");
                    li.dataset.bookmarkId = String(bm.id);

                    const jumpBtn = document.createElement("button");
                    jumpBtn.type = "button";
                    jumpBtn.className = "bm-jump";
                    jumpBtn.dataset.page = String(bm.page);

                    const strong = document.createElement("strong");
                    strong.textContent = `p. ${bm.page}`;
                    jumpBtn.appendChild(strong);

                    if (bm.label) {
                        const span = document.createElement("span");
                        span.textContent = bm.label;
                        jumpBtn.appendChild(span);
                    }

                    const delBtn = document.createElement("button");
                    delBtn.type = "button";
                    delBtn.className = "bm-del";
                    delBtn.dataset.bookmarkId = String(bm.id);
                    delBtn.title = "Delete bookmark";
                    delBtn.textContent = "✕";

                    li.appendChild(jumpBtn);
                    li.appendChild(delBtn);
                    bmList.appendChild(li);

                    if (bmInput) bmInput.value = "";
                    updateBookmarkCount();
                });
        });
    }

    updateHeaderUI();
})();
