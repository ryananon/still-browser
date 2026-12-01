function (hosts, native) {
    const send = window.fetch.bind(window);
    const maxResponse = 2 * 1024 * 1024;
    const hostMatches = (host, allowed) => host === allowed || host.endsWith('.' + allowed);
    const endpoint = new URL('/.well-known/still-userscript-request', location.origin).href;
    let ready;

    return (details) => {
        const controller = new AbortController();
        let timedOut = false;
        const timeout = Number(details.timeout) || 30000;
        const timer = setTimeout(() => {
            timedOut = true;
            controller.abort();
        }, Math.min(Math.max(1, timeout), 60000));
        const fail = (error) => {
            const callback = timedOut ? details.ontimeout
                : controller.signal.aborted ? details.onabort : details.onerror;
            callback?.({ readyState: 4, status: 0, error: error.message, context: details.context });
        };

        const request = async () => {
            const url = new URL(details.url, location.href);
            const allowed = hosts.some(host => host === '*'
                || (host === 'self' ? url.origin === location.origin
                    : hostMatches(url.hostname, host)));
            if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password || !allowed) {
                throw new Error('Destination is outside the userscript @connect rules.');
            }
            if (details.responseType && !['text', 'json'].includes(details.responseType)) {
                throw new Error('Still userscript requests support text and JSON responses.');
            }
            const method = String(details.method || 'GET').toUpperCase();
            const body = method === 'GET' || method === 'HEAD' ? undefined : details.data;
            if (native && url.protocol === 'https:' && !url.port && url.origin !== location.origin &&
                native[1].some(host => hostMatches(url.hostname, host))) {
                const [requestToken, replyToken] = native[0];
                const headers = { 'X-Still-Userscript': requestToken };
                ready ??= send(endpoint, { headers, credentials: 'omit', cache: 'no-store', redirect: 'error',
                    signal: AbortSignal.timeout(10000) })
                    .then(response => response.ok && response.json())
                    .then(reply => reply?.ready === replyToken, () => false);
                if (!await ready) throw new Error('Still userscript networking is unavailable on this page.');
                const response = await send(endpoint, {
                    method: 'POST', headers: { ...headers, 'Content-Type': 'application/json' },
                    credentials: 'omit', redirect: 'error', signal: controller.signal,
                    body: JSON.stringify({ url: url.href, method, headers: [...new Headers(details.headers)],
                        body, timeout: Math.round(Math.min(Math.max(1, timeout), 60000)) }),
                });
                if (!response.ok) throw new Error('Still userscript request failed.');
                const result = await response.json();
                if (result.error) throw new Error(result.error);
                return reply(details, url.href, result.status, '', result.headers, result.body);
            }
            const response = await send(url.href, {
                method,
                headers: details.headers,
                body,
                credentials: 'omit',
                redirect: 'error',
                signal: controller.signal,
            });
            const reader = response.body?.getReader();
            const decoder = new TextDecoder();
            let responseText = '';
            let bytes = 0;
            if (reader) {
                try {
                    while (true) {
                        const { value, done } = await reader.read();
                        if (done) break;
                        bytes += value.byteLength;
                        if (bytes > maxResponse) {
                            await reader.cancel();
                            throw new Error('Userscript response exceeds 2 MiB.');
                        }
                        responseText += decoder.decode(value, { stream: true });
                    }
                    responseText += decoder.decode();
                } finally {
                    reader.releaseLock();
                }
            }
            const headers = [...response.headers].map(([name, value]) => name + ': ' + value).join('\r\n');
            return reply(details, response.url, response.status, response.statusText, headers, responseText);
        };
        void request().then(reply => details.onload?.(reply), fail).finally(() => clearTimeout(timer));
        return { abort: () => controller.abort() };
    };

    function reply(details, finalUrl, status, statusText, responseHeaders, responseText) {
        return {
            readyState: 4, status, statusText, finalUrl, responseHeaders, responseText,
            context: details.context,
            response: details.responseType === 'json' ? JSON.parse(responseText) : responseText,
        };
    }
}
