const { test } = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const { runInNewContext } = require('node:vm');

const script = name => readFileSync(join(__dirname, '..', 'src', 'tray', name), 'utf8');
const origin = 'https://selfmanager.gdut.edu.cn';

function loginFixture(overrides = {}) {
    const form = {
        method: 'post', action: origin + '/login/verify;jsessionid=test',
        querySelector: selector => fields[selector],
        requestSubmit: () => { form.submitted = true; },
    };
    const password = { form };
    const submit = { form, hasAttribute: () => false };
    const fields = {
        'input[name="account"]': { form },
        'input[type="password"][name="password"]': password,
        'input[name="code"]': { form },
        'button[type="submit"]': submit,
    };
    const windowObj = overrides.window || {
        check: () => true,
        jQuery: target => ({ data: key => (target === form && key === 'validator' ? {} : null) }),
    };
    const login = runInNewContext(script('billing_login.js'), {
        location: { origin, pathname: '/login', href: origin + '/login' },
        document: { getElementById: () => form },
        window: windowObj,
        getComputedStyle: overrides.getComputedStyle || (() => ({ display: 'none' })),
        URL,
    });
    return { login, form, submit, password, fields, windowObj };
}

const credentials = { student_id: 'test', password: 'synthetic', code: '' };

test('only the expected login form receives credentials', () => {
    const { login, form, password } = loginFixture();
    assert.equal(login(null).kind, 'automatic');
    assert.equal(login(credentials), true);
    assert.equal(password.value, credentials.password);
    assert.equal(form.submitted, true);
});

test('revalidate the form at submit time before filling any credentials', () => {
    for (const change of [
        ({ form }) => { form.method = 'get'; },
        ({ form }) => { form.action = 'https://example.invalid/login/verify'; },
        ({ form }) => { form.action = origin + '/other'; },
        ({ form }) => { form.action = origin + '/login/verify;jsessionid=test/other'; },
        ({ form }) => { form.action = 'invalid'; },
        ({ password }) => { password.form = null; },
        ({ windowObj }) => { windowObj.check = undefined; },
        ({ windowObj }) => { windowObj.jQuery = () => ({ data: () => null }); },
        ...['formaction', 'formmethod'].map(key => ({ submit }) => {
            submit.hasAttribute = name => name === key;
        }),
    ]) {
        const fixture = loginFixture();
        assert.equal(fixture.login(null).kind, 'automatic');
        change(fixture);
        assert.equal(fixture.login(credentials), null);
        assert.equal(fixture.password.value, undefined);
        assert.equal(fixture.form.submitted, undefined);
    }
});

test('rejects secondary cpatchaDiv challenge and cross-origin captcha image', () => {
    const secondary = loginFixture({
        getComputedStyle: node => ({ display: node?.visible ? 'block' : 'none' }),
    });
    secondary.fields['#cpatchaDiv'] = { visible: true, childElementCount: 1 };
    assert.equal(secondary.login(null), null);
    assert.equal(secondary.login(credentials), null);
    assert.equal(secondary.password.value, undefined);

    const crossOrigin = loginFixture({
        getComputedStyle: node => ({ display: node?.visible ? 'block' : 'none' }),
    });
    const image = {
        complete: true,
        naturalWidth: 100,
        naturalHeight: 40,
        src: 'https://example.invalid/captcha.png',
    };
    crossOrigin.fields['#randomDiv'] = {
        visible: true,
        querySelector: selector => (selector === '#codeimage' ? image : null),
    };
    assert.equal(crossOrigin.login(null), null);
});

function traffic(page, makeRow = () => ({ flow: 1 })) {
    return runInNewContext(script('billing_traffic.js'), {
        location: { origin, pathname: '/dashboard' },
        URLSearchParams, AbortController, setTimeout, clearTimeout,
        fetch: async url => {
            const number = Number(new URL(url, origin).searchParams.get('pageNumber'));
            const [total, length] = page(number);
            const rows = Array.from({ length }, makeRow);
            return { ok: true, json: async () => ({ total, rows }) };
        },
    });
}

test('traffic accepts server-side page sizes and empty results', async () => {
    assert.equal((await traffic(n => [25, n === 3 ? 5 : 10])).total_mb, 25);
    assert.equal((await traffic(() => [0, 0])).total_mb, 0);
});

test('traffic leaves total_mb null when required flow field is missing', async () => {
    const result = await traffic(() => [1, 1], () => ({}));
    assert.equal(result.total_mb, null);
});

test('traffic rejects incomplete, overfull or changing page sets', async () => {
    for (const page of [
        n => [105, n === 1 ? 100 : 0],
        () => [2001, 100],
        n => n === 1 ? [105, 100] : [106, 5],
        () => [1, 2],
    ]) assert.equal(await traffic(page), null);
});
