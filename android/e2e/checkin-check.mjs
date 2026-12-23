// Follow-me check-in on the real phone: enrol with a short code from the FCU, turn Track on
// (in + pings), turn it off (out). The FCU roster is then read by the caller from the server side.
//   adb forward tcp:9229 localabstract:webview_devtools_remote_<pid>
//   PLAYWRIGHT_FROM=/path/to/package.json node android/e2e/checkin-check.mjs CODE [SECONDS_FOLLOWING]
// Uses a made-up IMEI (000000000000000) and clears it at the end. Exit code 1 if a check fails.
import { createRequire } from 'module';
const require = createRequire(process.env.PLAYWRIGHT_FROM || import.meta.url);
const { chromium } = require('playwright');

const [code, secs = '75'] = process.argv.slice(2);
if (!code) throw new Error('usage: checkin-check.mjs CODE [SECONDS]');
const browser = await chromium.connectOverCDP('http://127.0.0.1:9229');
const page = browser.contexts()[0].pages().find(p => p.url().startsWith('http://127.0.0.1:8340'));
if (!page) throw new Error('NautiK9 page not found in the WebView');
const errors = []; page.on('pageerror', e => errors.push(String(e)));
const results = []; const check = (name, ok, detail) => { results.push({ name, ok: !!ok, detail }); console.log((ok ? 'PASS ' : 'FAIL ') + name + (detail ? ' :: ' + detail : '')); };
const text = id => page.evaluate(i => (document.getElementById(i) || {}).innerText || '', id);
const settings = () => page.evaluate(() => fetch('/api/checkin/settings').then(r => r.json()));

await page.evaluate(() => switchTab('godseye', document.querySelector(`[onclick*="'godseye'"]`)));
await page.waitForTimeout(1500);
check('check-in card is on the God\'s Eye tab', await page.evaluate(() => !!document.getElementById('ciCard') && document.getElementById('ciCard').offsetParent !== null));
// start from off
await page.evaluate(() => { const t = document.getElementById('geTrack'); if (t.checked) { t.checked = false; geTrackToggle(false); } });
await page.waitForTimeout(1500);

await page.fill('#ciCode', code);
await page.evaluate(() => { const b = document.getElementById('ciBase'); if (!b.value) b.value = 'https://example.org/team/'; });
await page.evaluate(() => ciEnrol());
await page.waitForTimeout(4000);
let s = await settings();
check('the short code enrols the phone (over the internet)', s.configured === true, (await text('ciMsg')) + ' | incident ' + s.incident);
check('the token is not shown to the page', !JSON.stringify(s).includes('fcu1.'));

await page.fill('#ciPerson', 'Sam (test)');
await page.fill('#ciLabel', "Sam's phone");
await page.fill('#ciImei', '000000000000000');
await page.evaluate(() => ciSave());
await page.waitForTimeout(1500);
s = await settings();
check('name, device and IMEI saved; IMEI shown only as its last 4', s.person === 'Sam (test)' && s.imei_set && s.imei_tail === '0000', JSON.stringify({ p: s.person, l: s.device_label, tail: s.imei_tail }));

await page.evaluate(() => { const t = document.getElementById('geTrack'); t.checked = true; geTrackToggle(true); });
console.log('Track on; following for ' + secs + ' s');
await page.waitForTimeout(+secs * 1000);
s = await settings();
check('Track on checks in and pings', (s.state || {}).sent_total >= 2 && s.queued === 0, 'sent ' + (s.state || {}).sent_total + ', waiting ' + s.queued + ', status: ' + await text('ciStatus'));

await page.evaluate(() => { const t = document.getElementById('geTrack'); t.checked = false; geTrackToggle(false); });
await page.waitForTimeout(5000);
s = await settings();
check('Track off checks out', s.queued === 0 && !(s.state || {}).last_error, 'sent ' + (s.state || {}).sent_total + ' | ' + await text('ciStatus'));

// clear the made-up IMEI (the operator types the real one)
await page.evaluate(() => fetch('/api/checkin/settings', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ imei: '' }) }));
check('no page errors', errors.length === 0, errors.join(' | '));
await browser.close();
process.exitCode = results.every(r => r.ok) ? 0 : 1;
