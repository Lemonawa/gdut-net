((credentials) => {
    if (location.origin !== 'https://selfmanager.gdut.edu.cn' ||
        !/^\/login(?:\/|;|$)/.test(location.pathname)) return null;

    const form = document.getElementById('loginform');
    if (!form || form.method !== 'post') return null;
    const action = new URL(form.action);
    if (action.origin !== location.origin ||
        action.pathname.split(';')[0] !== '/login/verify' ||
        typeof window.check !== 'function' || !window.jQuery?.(form).data('validator')) return null;

    const account = form.querySelector('input[name="account"]');
    const password = form.querySelector('input[type="password"][name="password"]');
    const code = form.querySelector('input[name="code"]');
    const submit = form.querySelector('button[type="submit"]');
    if (!account || !password || !code || !submit) return null;
    if (submit.hasAttribute('formaction') || submit.hasAttribute('formmethod')) return null;

    const visible = node => Boolean(node && getComputedStyle(node).display !== 'none');
    const captcha = form.querySelector('#randomDiv');
    const requiresCode = visible(captcha) || code.required;
    const otherChallenge = form.querySelector('#cpatchaDiv');
    if (visible(otherChallenge) && otherChallenge.childElementCount) return null;

    if (credentials) {
        if (requiresCode && !credentials.code) return false;
        account.value = credentials.student_id;
        password.value = credentials.password;
        code.value = credentials.code;
        form.requestSubmit(submit);
        return true;
    }

    if (!requiresCode) return { kind: 'automatic' };
    const image = captcha?.querySelector('#codeimage');
    if (!image?.complete || !image.naturalWidth) return { kind: 'pending' };
    const width = image.naturalWidth;
    const height = image.naturalHeight;
    if (width > 512 || height > 128 || !height || new URL(image.src).origin !== location.origin) return null;
    const canvas = document.createElement('canvas');
    canvas.width = width;
    canvas.height = height;
    const ctx = canvas.getContext('2d');
    ctx.drawImage(image, 0, 0);
    const pixels = ctx.getImageData(0, 0, width, height).data;
    // 编码真实挑战图，答案仍由用户填写。
    let bytes = '';
    for (const byte of pixels) bytes += String.fromCharCode(byte);
    return { kind: 'challenge', width, height, rgba: btoa(bytes) };
})
