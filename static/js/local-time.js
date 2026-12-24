// Shows every <time> in the reader's own time zone, also in parts of the page that HTMX loads later.
(function () {
    "use strict";

    function localize(root) {
        root.querySelectorAll("time[datetime]").forEach((time) => {
            const date = new Date(time.dateTime);
            time.textContent = date.toLocaleString([], { dateStyle: "medium", timeStyle: "short" });
        });
    }

    localize(document);
    document.addEventListener("htmx:load", (event) => localize(event.detail.elt));
})();
