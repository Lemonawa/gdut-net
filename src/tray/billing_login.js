((credentials) => {
    if (location.origin !== 'https://selfmanager.gdut.edu.cn' ||
        !/^\/login(?:\/|;|$)/.test(location.pathname)) return null;

    const form = document.getElementById('loginform');
    if (!form || form.method !== 'post') return null;
    let action;
    try { action = new URL(form.action); } catch { return null; }
    if (action.origin !== location.origin ||
        !/^\/login\/verify(?:;jsessionid=[^/;]+)?$/.test(action.pathname) ||
        typeof window.check !== 'function' ||
        !window.jQuery?.(form).data('validator')) return null;

    const account = form.querySelector('input[name="account"]');
    const password = form.querySelector('input[type="password"][name="password"]');
    const code = form.querySelector('input[name="code"]');
    const submit = form.querySelector('button[type="submit"]');
    if (!account || !password || !code || !submit) return null;
    if ([account, password, code, submit].some(control => control.form !== form) ||
        submit.hasAttribute('formaction') || submit.hasAttribute('formmethod')) return null;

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
    if (!image) return null;
    if (!image.complete) return { kind: 'pending' };
    const width = image.naturalWidth;
    const height = image.naturalHeight;
    if (!width || !height || width > 512 || height > 128) return null;
    let imageUrl;
    try { imageUrl = new URL(image.src, location.href); } catch { return null; }
    if (imageUrl.origin !== location.origin) return null;
    const canvas = document.createElement('canvas');
    canvas.width = width;
    canvas.height = height;
    const ctx = canvas.getContext('2d');
    ctx.drawImage(image, 0, 0);
    const pixels = ctx.getImageData(0, 0, width, height).data;
    // 编码真实挑战图，答案仍由用户填写。分块转字符串避免 O(N^2) 拼接。
    const chunks = [];
    for (let i = 0; i < pixels.length; i += 8192) {
        chunks.push(String.fromCharCode.apply(null, pixels.subarray(i, i + 8192)));
    }
    return { kind: 'challenge', width, height, rgba: btoa(chunks.join('')) };
})
