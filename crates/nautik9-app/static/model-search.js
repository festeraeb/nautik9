// Searchable model lists (follows Jade Vault 2.28.1's intent; written for NautiK9, no Jade code).
// A model <select> with more than THRESHOLD options opens a list with a search box instead of the
// native dropdown: words in any order match, tap to choose, or use a typed name that is not listed.
// Applies to selects marked data-search-models (and the app's model pickers by id).
(function () {
    'use strict';
    const THRESHOLD = 8;
    const IDS = ['modelPick', 'smsModelTarget'];
    const css = document.createElement('style');
    css.textContent = '#n9MsOverlay{position:fixed;inset:0;z-index:10000;background:rgba(0,0,0,.55);display:none;align-items:flex-start;justify-content:center;padding-top:8vh}' +
        '#n9MsBox{background:var(--card-bg,#16202c);color:var(--text,#e6edf3);border:1px solid var(--border,#3a4a5e);border-radius:14px;width:min(560px,94vw);max-height:78vh;display:flex;flex-direction:column}' +
        '#n9MsBox input{margin:10px;padding:10px 12px;border-radius:10px;border:1px solid var(--border,#3a4a5e);background:#0b1220;color:inherit;font-size:16px}' +
        '#n9MsList{overflow:auto;padding:0 6px 10px}#n9MsList button{display:block;width:100%;text-align:left;padding:11px 12px;margin:2px 0;border:0;border-radius:9px;background:transparent;color:inherit;font-size:15px;min-height:44px}' +
        '#n9MsList button:hover,#n9MsList button:focus{background:rgba(88,166,255,.18)}#n9MsList button.cur{outline:1px solid var(--accent,#58a6ff)}#n9MsList .hint{opacity:.7;font-size:13px;padding:6px 12px}';
    document.head.appendChild(css);
    const ov = document.createElement('div'); ov.id = 'n9MsOverlay'; ov.setAttribute('role', 'dialog'); ov.setAttribute('aria-label', 'Choose a model');
    ov.innerHTML = '<div id="n9MsBox"><input id="n9MsQ" type="search" placeholder="Search models (words in any order)" autocomplete="off" data-novoice><div id="n9MsList"></div></div>';
    document.body.appendChild(ov);
    const q = ov.querySelector('#n9MsQ'), list = ov.querySelector('#n9MsList');
    let sel = null;

    const words = s => s.toLowerCase().split(/[\s/:_\-.]+/).filter(Boolean);
    function matches(text, query) { const t = text.toLowerCase(); return words(query).every(w => t.includes(w)); }

    function render() {
        const query = q.value.trim();
        const opts = [...sel.options].filter(o => !query || matches(o.text + ' ' + o.value, query));
        list.innerHTML = '';
        for (const o of opts.slice(0, 300)) {
            const b = document.createElement('button'); b.type = 'button'; b.textContent = o.text;
            if (o.value === sel.value) b.className = 'cur';
            b.onclick = () => choose(o.value);
            list.appendChild(b);
        }
        if (query && ![...sel.options].some(o => o.value === query)) {
            const b = document.createElement('button'); b.type = 'button'; b.textContent = 'Use "' + query + '" (not in the list)';
            b.onclick = () => { const o = new Option(query + ' (typed)', query); sel.add(o); choose(query); };
            list.appendChild(b);
        }
        if (!list.children.length) list.innerHTML = '<div class="hint">No model matches.</div>';
    }
    function open(s) { sel = s; q.value = ''; render(); ov.style.display = 'flex'; setTimeout(() => q.focus(), 30); }
    function close() { ov.style.display = 'none'; if (sel) sel.focus(); sel = null; }
    function choose(v) { const s = sel; close(); if (s.value !== v) { s.value = v; s.dispatchEvent(new Event('change', { bubbles: true })); } }

    q.addEventListener('input', render);
    q.addEventListener('keydown', e => { if (e.key === 'Escape') close(); if (e.key === 'Enter') { const b = list.querySelector('button'); if (b) b.click(); } });
    ov.addEventListener('click', e => { if (e.target === ov) close(); });

    function hook(s) {
        if (!s || s.dataset.n9ms) return; s.dataset.n9ms = '1';
        const intercept = e => { if (s.options.length > THRESHOLD) { e.preventDefault(); open(s); } };
        s.addEventListener('mousedown', intercept);
        s.addEventListener('touchstart', intercept, { passive: false });
        s.addEventListener('keydown', e => { if ((e.key === 'Enter' || e.key === ' ') && s.options.length > THRESHOLD) { e.preventDefault(); open(s); } });
    }
    function scan() { IDS.forEach(id => hook(document.getElementById(id))); document.querySelectorAll('select[data-search-models]').forEach(hook); }
    scan(); new MutationObserver(scan).observe(document.body, { childList: true, subtree: true });
    window.n9ModelSearch = { open: id => { const s = document.getElementById(id); if (s) open(s); }, matches };
})();
