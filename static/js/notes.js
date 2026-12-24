// Notes on the book page and in the reader. HTMX saves them; this looks after text that isn't saved.
(function () {
    "use strict";

    /** Whether something was typed that isn't saved yet. The reader asks before it reloads itself. */
    window.hasUnsavedNotes = () => {
        const fields = [...document.querySelectorAll(".note-form textarea")];
        return fields.some((field) => field.value.trim() !== field.defaultValue.trim());
    };

    window.addEventListener("beforeunload", (event) => {
        if (window.hasUnsavedNotes()) event.preventDefault();
    });

    // Whatever is typed while a note is being saved would disappear when the answer arrives.
    function setReadOnly(event, readOnly) {
        if (!event.target.matches(".note-form")) return;
        for (const field of event.target.elements) field.readOnly = readOnly;
    }
    document.addEventListener("htmx:beforeRequest", (e) => setReadOnly(e, true));
    document.addEventListener("htmx:afterRequest", (e) => setReadOnly(e, false));

    function report(event, reason) {
        const elt = (event.detail && event.detail.elt) || event.target;
        if (elt.closest(".note, .note-form")) {
            const verb = event.detail && event.detail.requestConfig && event.detail.requestConfig.verb;
            const action = verb === "delete" ? "deleted" : "saved";
            alert(`The note was not ${action}. ${reason}`);
        } else if (elt.closest("[data-alert-on-error]")) {
            alert(reason);
        }
    }
    document.addEventListener("htmx:responseError", (e) => report(e, e.detail.xhr.responseText));
    document.addEventListener("htmx:sendError", (e) => report(e, "Librarian can't be reached."));

    // Following a link in a note shouldn't close the book.
    document.addEventListener("click", (event) => {
        const link = event.target.closest(".note-body a");
        if (link) link.target = "_blank";
    });
})();
