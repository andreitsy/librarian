// Keeps a book loading when the connection fails. PDF.js requests each part of a book only once. If
// that goes wrong, the part is missing for good: its pages stay blank, and annotations can't be saved,
// because that takes the whole book.
(function () {
    "use strict";

    const shell = document.getElementById("reader-shell");
    if (!shell) return;

    const RETRY_AFTER_MS = 2000;
    const MAX_SILENCE_MS = 30000;
    const bookUrl = new URL(shell.dataset.rawPdfUrl, window.location).href;
    let isGone = false; // whether the server no longer has this version of the book

    // PDF.js announces itself before it opens the book.
    document.addEventListener("webviewerloaded", (event) => {
        const viewer = event.detail.source;
        const request = viewer.fetch.bind(viewer);
        viewer.fetch = (url, options) =>
            String(url).startsWith(bookUrl) ? load(viewer, request, url, options) : request(url, options);
    });

    function checkIfGone(response) {
        if (response.status !== 404 && response.status !== 410) return;
        isGone = true;
        document.dispatchEvent(new Event("bookgone"));
    }

    /** Like `fetch`, but if the connection is lost on the way, the rest of the answer is still to come. */
    async function load(viewer, request, url, options) {
        const headers = new viewer.Headers(options.headers);
        const range = /^bytes=(\d+)-(\d+)$/.exec(headers.get("Range"));

        /** Request the bytes from `first` to `last` until they come. */
        async function requestPart(first, last) {
            headers.set("Range", `bytes=${first}-${last}`);
            while (!isGone) {
                const response = await request(url, { ...options, headers }).catch(() => null);
                if (response && response.status === 206) return response;
                options.signal.throwIfAborted();
                if (response) {
                    checkIfGone(response);
                    response.body?.cancel().catch(() => {}); // or it would keep a connection busy
                }
                await new Promise((resolve) => setTimeout(resolve, RETRY_AFTER_MS));
            }
            throw new Error("the rest of the book is gone");
        }

        let position = range ? Number(range[1]) : 0;
        const response = range
            ? await requestPart(position, Number(range[2]))
            : await request(url, options);
        checkIfGone(response);
        const end = position + Number(response.headers.get("Content-Length"));
        if (!response.ok || end === position) return response;

        let reader = response.body.getReader();
        const body = new viewer.ReadableStream({
            async pull(controller) {
                for (;;) {
                    const chunk = await nextChunk(reader);
                    if (chunk) {
                        position += chunk.byteLength;
                        controller.enqueue(chunk);
                        return;
                    }
                    if (position >= end) {
                        controller.close();
                        return;
                    }
                    options.signal.throwIfAborted();
                    reader = (await requestPart(position, end - 1)).body.getReader();
                }
            },
            cancel: (reason) => reader.cancel(reason),
        });
        const { status, statusText } = response;
        const whole = new viewer.Response(body, { status, statusText, headers: response.headers });
        // PDF.js checks that all parts come from the same place.
        return Object.defineProperty(whole, "url", { value: response.url });
    }

    /** The next part of an answer, or `null` at its end or when the connection is lost. */
    async function nextChunk(reader) {
        let timer;
        // A connection can also be lost without anyone noticing, for example while a laptop sleeps.
        const silence = new Promise((resolve) => {
            timer = setTimeout(resolve, MAX_SILENCE_MS, { silent: true });
        });
        const part = await Promise.race([reader.read(), silence]).catch(() => ({ done: true }));
        clearTimeout(timer);
        if (part.silent) reader.cancel().catch(() => {});
        return part.value || null;
    }
})();
