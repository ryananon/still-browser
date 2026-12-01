(() => {
    const editNotice = 'still-browser:document-edited';
    let edited = false;

    function recordEdit() {
        edited = true;
        if (window !== window.top) window.top.postMessage(editNotice, '*');
    }

    for (const type of ['input', 'change', 'compositionstart']) {
        window.addEventListener(type, (event) => {
            if (event.isTrusted) recordEdit();
        }, true);
    }
    if (window === window.top) {
        window.addEventListener('message', (event) => {
            if (event.data === editNotice) edited = true;
        });
    }

    function canRelease() {
        if (edited || window.onbeforeunload) return false;
        for (const control of document.querySelectorAll('input, textarea, select')) {
            if (control instanceof HTMLSelectElement) {
                if (control.multiple && Array.from(control.options).some(
                    option => option.selected !== option.defaultSelected,
                )) return false;
            } else if (control.type === 'checkbox' || control.type === 'radio') {
                if (control.checked !== control.defaultChecked) return false;
            } else if (!control.matches('input[type=hidden], input[type=range], input[type=color], input[type=button], input[type=submit], input[type=reset], input[type=image]')
                       && control.value !== control.defaultValue) {
                return false;
            }
        }
        for (const media of document.querySelectorAll('audio, video')) {
            if (!media.paused && !media.ended) return false;
        }
        const focus = document.activeElement;
        if (focus?.isContentEditable || focus?.matches('iframe, frame, embed, object')) return false;
        return true;
    }

    Object.defineProperty(window, '__stillCanRelease', { value: canRelease });
})();
