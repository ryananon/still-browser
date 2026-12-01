function (rules, info, timing, requestFactory, body) {
    if (window.top !== window || !['http:', 'https:'].includes(location.protocol)) return;

    const matchesGlob = (value, parts) => {
        if (parts.length === 1) return value === parts[0];
        const prefix = parts[0];
        const suffix = parts[parts.length - 1];
        if (!value.startsWith(prefix) || !value.endsWith(suffix)) return false;
        let offset = prefix.length;
        const limit = value.length - suffix.length;
        if (offset > limit) return false;
        for (let index = 1; index < parts.length - 1; index++) {
            const part = parts[index];
            if (!part) continue;
            const found = value.indexOf(part, offset);
            if (found === -1 || found + part.length > limit) return false;
            offset = found + part.length;
        }
        return true;
    };
    const matches = (rule) => {
        if (rule.kind === 'glob') return matchesGlob(location.href, rule.parts);
        if (rule.scheme !== '*' && location.protocol !== rule.scheme + ':') return false;
        const host = location.hostname;
        if (rule.host !== '*' && host !== rule.host &&
            !(rule.subdomains && host.endsWith('.' + rule.host))) return false;
        return matchesGlob(location.pathname + location.search, rule.path);
    };
    let allowed = false;
    for (const [rule, exclude] of rules) {
        if (matches(rule)) {
            if (exclude) return;
            allowed = true;
        }
    }
    if (!allowed) return;

    const request = requestFactory?.();
    const addStyle = (css) => {
        const style = document.createElement('style');
        style.textContent = css;
        const attach = () => (document.head || document.documentElement).append(style);
        if (document.documentElement) attach();
        else document.addEventListener('DOMContentLoaded', attach, { once: true });
        return style;
    };
    const log = console.log.bind(console);
    const gm = Object.freeze({ info, addStyle: async (css) => addStyle(css) });
    const run = () => {
        try {
            body.call(window, gm, info, addStyle, log, window, request);
        } catch (error) {
            console.error('Still userscript ' + info.script.name, error);
        }
    };

    if (timing === 'start') {
        if (document.documentElement) run();
        else {
            const root = new MutationObserver(() => {
                if (document.documentElement) {
                    root.disconnect();
                    run();
                }
            });
            root.observe(document, { childList: true });
        }
    } else {
        const ready = timing === 'end' ? run : () => setTimeout(run, 0);
        if (document.readyState === 'loading') {
            document.addEventListener('DOMContentLoaded', ready, { once: true });
        } else {
            ready();
        }
    }
}
