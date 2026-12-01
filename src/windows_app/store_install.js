(() => {
    if (window !== window.top || location.origin !== 'https://chromewebstore.google.com') return;

    window.addEventListener('click', event => {
        if (!event.isTrusted || event.defaultPrevented
            || !/^\/detail\/(?:[^/]+\/)?[a-p]{32}\/?$/.test(location.pathname)) return;
        const button = event.composedPath().find(node =>
            node instanceof Element && node.matches('button, [role="button"]'));
        if (!button || button.matches(':disabled, [aria-disabled="true"]')) return;
        const isInstall = [button.getAttribute('aria-label'), button.textContent].some(
            label => /^add to (chrome|desktop)$/i.test(label?.trim() ?? ''));
        if (!isInstall) return;

        event.preventDefault();
        event.stopImmediatePropagation();
        const request = new URL(location.href);
        request.searchParams.append('__still_install', '1');
        location.assign(request);
    }, true);
})();
