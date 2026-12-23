// Voice to text for every text field in the app (2026-11-30).
// One mic button follows the focused field; tap to dictate, tap again to stop. Words appear live.
// On the phone the Android bridge (Voice.java, on-device recognizer when the phone has one) does the
// listening; in a desktop browser the Web Speech API does. Nothing here records or stores audio.
// Fields are skipped when they are passwords, tokens, keys, addresses or numbers, or carry data-novoice.
(function () {
    'use strict';
    const A = window.NautiK9Android;
    const SR = window.SpeechRecognition || window.webkitSpeechRecognition;
    const haveAndroid = !!(A && A.voiceStart && A.voiceAvailable && (() => { try { return A.voiceAvailable(); } catch (e) { return false; } })());
    if (!haveAndroid && !SR) return; // no recognizer anywhere: show nothing rather than a button that cannot work

    const SKIP = /(token|secret|password|passwd|key|url|addr|host|port|uuid|mac|ip\b|email|imei|pin)/i;
    function dictatable(el) {
        if (!el || el.disabled || el.readOnly || el.dataset.novoice !== undefined) return false;
        if (el.tagName === 'TEXTAREA') return true;
        if (el.tagName !== 'INPUT') return false;
        const t = (el.getAttribute('type') || 'text').toLowerCase();
        if (!['text', 'search', ''].includes(t)) return false;
        return !SKIP.test((el.id || '') + ' ' + (el.name || '') + ' ' + (el.placeholder || '') + ' ' + (el.autocomplete || ''));
    }

    const btn = document.createElement('button');
    btn.type = 'button';
    btn.id = 'n9VoiceBtn';
    btn.setAttribute('aria-label', 'Dictate into this field');
    btn.title = 'Dictate (tap again to stop)';
    btn.textContent = '\u{1F3A4}';
    btn.style.cssText = 'position:absolute;z-index:9999;display:none;width:40px;height:40px;border-radius:50%;border:2px solid var(--border,#3a4a5e);' +
        'background:var(--card-bg,#16202c);color:var(--text,#e6edf3);font-size:20px;line-height:1;padding:0;box-shadow:0 2px 8px rgba(0,0,0,.35);cursor:pointer';
    const status = document.createElement('div');
    status.id = 'n9VoiceStatus';
    status.setAttribute('role', 'status');
    status.style.cssText = 'position:absolute;z-index:9999;display:none;max-width:260px;padding:4px 8px;border-radius:8px;font-size:12px;' +
        'background:rgba(5,11,20,.9);color:#f4f1e6';
    document.body.appendChild(btn);
    document.body.appendChild(status);

    let field = null, listening = false, base = '', caret = 0, tail = '', live = '', webRec = null, hideTimer = null;
    const ids = new WeakMap(); let n = 0;
    const fieldId = el => { if (!ids.has(el)) ids.set(el, 'f' + (++n)); return ids.get(el); };

    // Where a field sits in this page's viewport, also when it is inside a same-origin frame (Wayfinder).
    function rectOf(el) {
        const b = el.getBoundingClientRect();
        let x = b.left, y = b.top, w = el.ownerDocument.defaultView;
        while (w && w !== window && w.frameElement) {
            const fe = w.frameElement, f = fe.getBoundingClientRect();
            x += f.left + fe.clientLeft; y += f.top + fe.clientTop;
            w = w.parent;
        }
        return { left: x, top: y, right: x + b.width, width: b.width, height: b.height };
    }
    function place() {
        if (!field) return;
        const r = rectOf(field);
        if (r.width === 0 && r.height === 0) { btn.style.display = 'none'; return; }
        const top = window.scrollY + r.top + Math.min(r.height, 44) / 2 - 20;
        const left = window.scrollX + r.right - 44;
        btn.style.top = Math.max(0, top) + 'px';
        btn.style.left = Math.max(0, left) + 'px';
        status.style.top = (window.scrollY + r.top - 26) + 'px';
        status.style.left = Math.max(4, window.scrollX + r.left) + 'px';
        btn.style.display = 'block';
    }
    function say(t) { status.textContent = t || ''; status.style.display = t ? 'block' : 'none'; }
    function look(on) {
        btn.style.background = on ? '#c62828' : 'var(--card-bg,#16202c)';
        btn.style.borderColor = on ? '#ff8a80' : 'var(--border,#3a4a5e)';
        btn.setAttribute('aria-pressed', on ? 'true' : 'false');
    }
    // Write base + live text into the field without losing what was before or after the cursor.
    function show(text) {
        if (!field) return;
        live = text;
        const sep = base && !/\s$/.test(base) && text ? ' ' : '';
        field.value = base + sep + text + tail;
        const pos = (base + sep + text).length;
        try { field.setSelectionRange(pos, pos); } catch (e) { }
        const W = field.ownerDocument.defaultView || window; // the frame's own Event, so its framework sees the edit
        field.dispatchEvent(new W.Event('input', { bubbles: true }));
    }
    function commit(text) {
        show(text);
        const sep = base && !/\s$/.test(base) && text ? ' ' : '';
        base = base + sep + text; live = '';
    }

    function start() {
        if (!field) return;
        caret = field.selectionStart != null ? field.selectionStart : field.value.length;
        base = field.value.slice(0, caret); tail = field.value.slice(caret); live = '';
        listening = true; look(true); say('Listening...');
        // The full tag first (en-US): the phone's on-device recognizer refuses a bare "en".
        const lang = navigator.language || document.documentElement.lang || '';
        if (haveAndroid) { A.voiceStart(fieldId(field), lang); return; }
        webRec = new SR();
        webRec.lang = lang; webRec.interimResults = true; webRec.continuous = false;
        webRec.onresult = ev => {
            let fin = '', part = '';
            for (let i = ev.resultIndex; i < ev.results.length; i++) (ev.results[i].isFinal ? (fin += ev.results[i][0].transcript) : (part += ev.results[i][0].transcript));
            if (fin) commit(fin.trim()); else show(part.trim());
        };
        webRec.onerror = ev => { say('Voice: ' + (ev.error || 'error')); stopLook(); };
        webRec.onend = () => stopLook();
        try { webRec.start(); } catch (e) { say('Voice: ' + e.message); stopLook(); }
    }
    function stop() {
        if (haveAndroid) { try { A.voiceStop(); } catch (e) { } } else if (webRec) { try { webRec.stop(); } catch (e) { } }
    }
    function stopLook() {
        listening = false; look(false);
        clearTimeout(hideTimer); hideTimer = setTimeout(() => { if (!listening) say(''); }, 2500);
    }

    // Answers from Voice.java: {id, text, final, on_device, error?}
    // The phone has one recognizer and one callback, shared with the chat's Talk button and the Familiar frame
    // (index.html, set before this file loads). An answer that is not for our field goes on to them: replacing
    // their handler here is why Mack never heard anyone (found on the phone 2026-12-23).
    const others = window.n9OnVoice;
    window.n9OnVoice = function (r) {
        if (!r) return;
        if (!field || r.id !== fieldId(field)) { if (typeof others === 'function') others(r); return; }
        if (r.error) { if (live) commit(live); say('Voice: ' + r.error); stopLook(); return; }
        if (!r.final) { if (r.text) { show(r.text); say(r.on_device ? 'Listening (on this phone)...' : 'Listening...'); } return; }
        const got = r.text || live || '';
        commit(got); stopLook();
        say(got ? 'Done' : 'Nothing heard');
    };

    // Keep the field focused when the button is pressed (so the keyboard and cursor stay put).
    btn.addEventListener('mousedown', e => e.preventDefault());
    btn.addEventListener('touchstart', e => e.preventDefault(), { passive: false });
    btn.addEventListener('touchend', e => { e.preventDefault(); btn.click(); }, { passive: false });
    btn.addEventListener('click', () => { if (listening) stop(); else start(); });

    function onFocusIn(e) {
        if (dictatable(e.target)) {
            if (listening && field !== e.target) stop();
            if (field && field !== e.target && field.dataset.n9vpad !== undefined) { field.style.paddingRight = field.dataset.n9vpad; delete field.dataset.n9vpad; }
            field = e.target;
            if (field.dataset.n9vpad === undefined) { field.dataset.n9vpad = field.style.paddingRight || ''; field.style.paddingRight = '48px'; }
            place();
        }
    }
    // The focused element, looking through same-origin frames (the page itself only sees the <iframe>).
    function deepActive() {
        let a = document.activeElement;
        try { while (a && a.tagName === 'IFRAME' && a.contentDocument) a = a.contentDocument.activeElement; } catch (e) { }
        return a;
    }
    function onFocusOut() {
        setTimeout(() => {
            const a = deepActive();
            if (!listening && !dictatable(a) && a !== btn) {
                btn.style.display = 'none';
                if (field && field.dataset.n9vpad !== undefined) { field.style.paddingRight = field.dataset.n9vpad; delete field.dataset.n9vpad; }
                field = null;
            }
        }, 150);
    }
    function onKey(e) { if (listening && e.key === 'Escape') stop(); }

    // Same listeners in every same-origin frame (the built-in tools such as Wayfinder open in one), and again
    // each time a frame loads a new page. Cross-origin frames (the God's Eye globe on its own port) and the
    // sandboxed webxdc mini apps (opaque origin, sealed on purpose) cannot be reached from here.
    const hooked = new WeakSet();
    function hookFrame(fr) { let d = null; try { d = fr.contentDocument; } catch (e) { } if (d) hookDoc(d); }
    function hookDoc(doc) {
        if (hooked.has(doc)) return;
        hooked.add(doc);
        doc.addEventListener('focusin', onFocusIn);
        doc.addEventListener('focusout', onFocusOut);
        doc.addEventListener('keydown', onKey);
        const w = doc.defaultView;
        if (w) { w.addEventListener('scroll', place, { passive: true }); w.addEventListener('resize', place); }
        doc.addEventListener('scroll', place, { passive: true, capture: true }); // inner scrolling boxes too
        doc.addEventListener('load', e => { if (e.target && e.target.tagName === 'IFRAME') hookFrame(e.target); }, true);
        doc.querySelectorAll('iframe').forEach(hookFrame);
    }
    hookDoc(document);
    window.n9Voice = { start: () => start(), stop: () => stop(), android: haveAndroid };
})();
