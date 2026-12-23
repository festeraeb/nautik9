// Mack as a PNGtuber (follows Jade Vault 2.29.0's intent; written for NautiK9, no Jade code).
// Jade's PNGtuber is a layered drawing with expression frames; Mack is one photo, so here the photo
// itself is animated: idle breathing and an occasional nod, a lean toward the pointer or finger,
// a "jaw" that flaps to the measured loudness of the server voice (Web Audio analyser on the reply
// audio) or to word boundaries of the browser voice, and mood poses (excited hop, concerned droop).
// Settings -> Avatar: Animated (PNGtuber) or Still. Reduced motion (system or the app's Motion
// setting) always means still. No WebGL; nothing leaves the phone.
(function () {
    'use strict';
    const KEY = 'nautik9_avatar_style';
    const bezel = document.getElementById('avatarBezel');
    const img = bezel && bezel.querySelector('.avatar-img');
    if (!bezel || !img) return;
    const css = document.createElement('style');
    css.textContent = '.avatar-bezel.n9pt{overflow:visible}.avatar-bezel.n9pt .avatar-img{transform-origin:50% 85%;will-change:transform;transition:filter .4s}' +
        '.avatar-bezel.n9pt.talking .avatar-img{animation:none}.avatar-bezel.n9pt.mood-concerned .avatar-img{filter:saturate(.75) brightness(.95)}';
    document.head.appendChild(css);

    const style = () => { try { return localStorage.getItem(KEY) || 'pngtuber'; } catch (e) { return 'pngtuber'; } };
    const reduced = () => (window.matchMedia && matchMedia('(prefers-reduced-motion: reduce)').matches) ||
        (() => { try { return (localStorage.getItem('nautik9_motion') === 'off' || document.documentElement.dataset.motion === 'off'); } catch (e) { return false; } })();
    const active = () => style() === 'pngtuber' && !reduced();

    let talking = false, level = 0, lean = 0, leanTarget = 0, nod = 0, nodUntil = 0, nextNod = performance.now() + 4000, hop = 0, raf = 0;
    let ctx = null, analyser = null, buf = null, wired = new WeakSet();

    function wireAudio(a) {
        if (!a || wired.has(a)) return;
        try {
            ctx = ctx || new (window.AudioContext || window.webkitAudioContext)();
            const src = ctx.createMediaElementSource(a);
            analyser = ctx.createAnalyser(); analyser.fftSize = 512; buf = new Uint8Array(analyser.fftSize);
            src.connect(analyser); analyser.connect(ctx.destination); wired.add(a);
            if (ctx.state === 'suspended') ctx.resume();
        } catch (e) { analyser = null; }
    }
    function measure() {
        if (!analyser || !buf) return null;
        analyser.getByteTimeDomainData(buf);
        let s = 0; for (let i = 0; i < buf.length; i++) { const v = (buf[i] - 128) / 128; s += v * v; }
        return Math.min(1, Math.sqrt(s / buf.length) * 4);
    }

    function frame(t) {
        raf = 0;
        if (!active()) { img.style.transform = ''; bezel.classList.remove('n9pt'); return; }
        bezel.classList.add('n9pt');
        // talking level: measured for the server voice, decaying pulses for the browser voice
        const m = talking ? measure() : null;
        level = m != null ? level * 0.5 + m * 0.5 : level * 0.88;
        if (!talking && level < 0.01) level = 0;
        // idle nod every 6-12 s; excited moods hop once
        if (!talking && t > nextNod) { nodUntil = t + 700; nextNod = t + 6000 + Math.random() * 6000; }
        nod = t < nodUntil ? Math.sin((1 - (nodUntil - t) / 700) * Math.PI) * 5 : 0;
        hop *= 0.9;
        lean += (leanTarget - lean) * 0.08;
        const breathe = 1 + Math.sin(t / 1100) * 0.015;
        const concerned = bezel.classList.contains('mood-concerned');
        const jaw = 1 + level * 0.12, squash = 1 - level * 0.04;
        const rot = lean * 7 + nod + (concerned ? 4 : 0);
        img.style.transform = `translateY(${(-hop * 8 + (concerned ? 2 : 0)).toFixed(2)}px) rotate(${rot.toFixed(2)}deg) scale(${(breathe * squash).toFixed(4)}, ${(breathe * jaw).toFixed(4)})`;
        raf = requestAnimationFrame(frame);
    }
    const kick = () => { if (!raf) raf = requestAnimationFrame(frame); };

    // lean toward the pointer or finger anywhere on the page
    window.addEventListener('pointermove', e => {
        const r = bezel.getBoundingClientRect(); const cx = r.left + r.width / 2;
        leanTarget = Math.max(-1, Math.min(1, (e.clientX - cx) / (window.innerWidth / 2)));
    }, { passive: true });
    window.addEventListener('pointerleave', () => { leanTarget = 0; });

    // talking state from the page's own voice code (n9Talking is a global function there)
    const origTalking = window.n9Talking;
    if (typeof origTalking === 'function') {
        window.n9Talking = function (on) {
            origTalking(on); talking = !!on;
            if (on && typeof n9Audio !== 'undefined' && n9Audio) wireAudio(n9Audio); // eslint-disable-line no-undef
            kick();
        };
    }
    // browser voice: pulse on each word (no audio stream to measure)
    const origSpeak = window.speechSynthesis && window.speechSynthesis.speak.bind(window.speechSynthesis);
    if (origSpeak) {
        window.speechSynthesis.speak = function (u) {
            try { const prev = u.onboundary; u.onboundary = ev => { level = Math.max(level, 0.85); if (prev) prev(ev); }; } catch (e) { }
            return origSpeak(u);
        };
    }
    // moods: an excited reply makes Mack hop once
    new MutationObserver(() => { if (bezel.classList.contains('mood-excited')) hop = 1; kick(); }).observe(bezel, { attributes: true, attributeFilter: ['class'] });

    window.n9Avatar = {
        style, set(v) { try { localStorage.setItem(KEY, v === 'still' ? 'still' : 'pngtuber'); } catch (e) { } kick(); if (v === 'still') { img.style.transform = ''; bezel.classList.remove('n9pt'); } },
        _state: () => ({ talking, level, lean, active: active() })
    };
    kick();
})();
