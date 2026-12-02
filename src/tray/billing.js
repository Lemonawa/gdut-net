(() => {
    if (location.origin !== 'https://selfmanager.gdut.edu.cn' ||
        !/^\/dashboard\/?(?:;|$)/.test(location.pathname)) return null;

    const text = node => node?.textContent.trim() ?? '';
    const findLabel = (selector, name) => [...document.querySelectorAll(selector)]
        .find(node => text(node).replace(/[：:]\s*$/, '') === name);

    const amount = findLabel('dl > dd', '账户余额')?.previousElementSibling;
    const balance = amount?.tagName === 'DT'
        ? text(amount).match(/^[¥￥]?\s*(-?(?:\d+|\d{1,3}(?:,\d{3})+)(?:\.\d+)?)\s*元?$/)?.[1]
        : null;
    const expiryLabel = [...document.querySelectorAll('.row > label')]
        .find(node => text(node).startsWith('到期日'));
    const date = text(expiryLabel?.nextElementSibling)
        .match(/(\d{4})[-/年](\d{1,2})[-/月](\d{1,2})(?!\d)/);
    const months = text(document.querySelector('span.leftMonths')).match(/^\d+$/)?.[0];
    return {
        balance: balance?.replace(/,/g, '') ?? null,
        expires: date ? date.slice(1).map(part => part.padStart(2, '0')).join('-') : null,
        months: months ? Number(months) : null,
    };
})()
