// Both Talk buttons, end to end in the page, with a stand-in for the Android bridge (no phone needed).
//   node android/e2e/talk-check.mjs [path to playwright-core]      exit 0 = all pass
// It serves the real index.html and static/*.js, answers voiceStart() the way Voice.java does, and looks at
// what reaches the chat field, the chat request and the Familiar frame.
import http from 'node:http'; import fs from 'node:fs'; import path from 'node:path'; import { fileURLToPath, pathToFileURL } from 'node:url';
const here = path.dirname(fileURLToPath(import.meta.url)), app = path.join(here, '../../crates/nautik9-app');
const pw = process.argv[2] || 'playwright-core';
const { chromium } = await import(pw.startsWith('/') ? pathToFileURL(path.join(pw, 'index.mjs')).href : pw);
const srv = http.createServer((q, r) => {
  const p = new URL(q.url, 'http://x').pathname;
  const f = p === '/' ? path.join(app, 'src/index.html') : p.startsWith('/static/') ? path.join(app, p.slice(1)) : null;
  if (f && fs.existsSync(f)) { r.setHeader('content-type', f.endsWith('.js') ? 'text/javascript' : f.endsWith('.css') ? 'text/css' : 'text/html'); return r.end(fs.readFileSync(f)); }
  r.statusCode = 404; r.setHeader('content-type', 'application/json'); r.end('{"error":"test server"}');
}).listen(0, '127.0.0.1');
await new Promise(r => srv.on('listening', r));
const b = await chromium.launch({ channel: 'chrome', headless: true });
const page = await b.newPage();
await page.addInitScript(() => {
  if (window !== window.top) return;
  window.asked = []; window.next = null; window.stops = 0;
  window.NautiK9Android = new Proxy({
    voiceAvailable: () => true, ttsStop() {}, ttsSpeak() {}, voiceStop() { window.stops++; },
    voiceStart(id, lang) { window.asked.push(id); const n = window.next || []; window.next = null; n.forEach((r, i) => setTimeout(() => window.n9OnVoice(Object.assign({ id, on_device: true }, r)), 30 * (i + 1))); },
  }, { get: (t, k) => k in t ? t[k] : undefined });
});
await page.route('https://cesarops.com/**', r => r.fulfill({ contentType: 'text/html', body:
  '<script>window.got=[];addEventListener("message",e=>got.push(e.data));</script>' }));
await page.goto(`http://127.0.0.1:${srv.address().port}/`);
await page.waitForTimeout(500);
let bad = 0; const ok = (n, c, x) => { console.log((c ? 'PASS ' : 'FAIL ') + n + (c ? '' : '  got ' + JSON.stringify(x))); if (!c) bad++; };
const heard = [{ text: '', final: false }, { text: 'hello', final: false }, { text: 'hello mack', final: true }];

await page.evaluate(() => { window.sent = []; window.doChat = () => { sent.push(document.getElementById('chatInput').value); }; });
let r = await page.evaluate(async h => { next = h; toggleChatTalk(); await new Promise(r => setTimeout(r, 300)); return { sent, btn: chatTalkBtn.innerText || chatTalkBtn.textContent }; }, heard);
ok('chat Talk: the words are sent to Mack', r.sent[0] === 'hello mack', r);
ok('chat Talk: the button goes back to Talk', /Talk/.test(r.btn), r);
r = await page.evaluate(async () => { sent.length = 0; next = [{ text: '', final: true, error: 'no speech heard' }]; toggleChatTalk(); await new Promise(r => setTimeout(r, 300)); return { sent, says: chatTalkNote && chatTalkNote.textContent }; }).catch(e => String(e).slice(0, 120));
ok('chat Talk: an error is shown and nothing is sent', r.sent && r.sent.length === 0 && /no speech heard/.test(r.says || ''), r);

await page.evaluate(() => toggleFamiliarMack(true)); await page.waitForTimeout(400);
const fam = page.frames().find(f => f.url().includes('/mack/'));
await page.evaluate(h => { next = h; }, heard);
await fam.evaluate(() => parent.postMessage({ type: 'n9-voice-start', id: 'fv-1', lang: 'en-US' }, '*'));
await page.waitForTimeout(400);
r = await fam.evaluate(() => got.filter(m => m && m.type === 'n9-voice-result'));
ok('Familiar Talk: the words reach the frame', r.some(m => m.id === 'fv-1' && m.final && m.text === 'hello mack'), r);

r = await page.evaluate(async h => { const t = document.createElement('textarea'); t.id = 'plainField'; document.body.appendChild(t); t.focus(); await new Promise(r => setTimeout(r, 50)); next = h; n9Voice.start(); await new Promise(r => setTimeout(r, 300)); return t.value; }, heard);
ok('field dictation still works', r === 'hello mack', r);
await b.close(); srv.close();
console.log(bad ? bad + ' FAILED' : 'all pass'); process.exit(bad ? 1 : 0);
