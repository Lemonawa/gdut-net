(async () => {
    const origin = 'https://selfmanager.gdut.edu.cn';
    if (location.origin !== origin || !/^\/dashboard\/?(?:;|$)/.test(location.pathname)) return null;

    const date = new Intl.DateTimeFormat('en-CA', {
        timeZone: 'Asia/Shanghai', year: 'numeric', month: '2-digit', day: '2-digit',
    });
    const now = Date.now();
    const start_date = date.format(now - 6 * 86400000);
    const end_date = date.format(now);
    const pageSize = 100;
    const maxPages = 20;
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 12000);

    async function loadPage(pageNumber) {
        const query = new URLSearchParams({
            startTime: start_date, endTime: end_date, pageNumber, pageSize, sortOrder: 'desc',
        });
        const response = await fetch(`/bill/getUserOnlineLog?${query}`, {
            credentials: 'same-origin', redirect: 'error', signal: controller.signal,
        });
        if (!response.ok) throw new Error('Traffic request failed');
        const { total, rows } = await response.json();
        const count = typeof total === 'string' && /^\d+$/.test(total) ? Number(total) : total;
        if (!Number.isSafeInteger(count) || count < 0 || !Array.isArray(rows)) {
            throw new Error('Invalid traffic page');
        }
        return { count, rows };
    }

    function mb(value) {
        if (value == null || value === '') return 0;
        if (typeof value === 'string' && /^\d+(?:\.\d+)?$/.test(value.trim())) value = Number(value);
        return Number.isFinite(value) && value >= 0 ? value : null;
    }

    function requiredMb(value) {
        if (value == null || value === '') return null;
        return mb(value);
    }

    function add(total, ...values) {
        if (total === null || values.some(value => value === null)) return null;
        return total + values.reduce((sum, value) => sum + value, 0);
    }

    let total_mb = 0;
    let upload_mb = 0;
    let download_mb = 0;
    function addRows(rows) {
        for (const row of rows) {
            total_mb = add(total_mb, requiredMb(row?.flow));
            upload_mb = add(upload_mb, mb(row?.chinanetUpFlow), mb(row?.internetUpFlow));
            download_mb = add(download_mb, mb(row?.chinanetDownFlow), mb(row?.internetDownFlow));
        }
    }

    try {
        const first = await loadPage(1);
        addRows(first.rows);
        let loaded = first.rows.length;
        for (let page = 2; loaded < first.count && page <= maxPages; page++) {
            const next = await loadPage(page);
            if (next.count !== first.count || next.rows.length === 0) return null;
            addRows(next.rows);
            loaded += next.rows.length;
        }
        if (loaded !== first.count) return null;
        return { start_date, end_date, total_mb, upload_mb, download_mb };
    } catch {
        return null;
    } finally {
        clearTimeout(timeout);
    }
})()
