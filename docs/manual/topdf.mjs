import { spawn } from 'child_process'; import fs from 'fs'; import { pathToFileURL } from 'url';
const [, , html, out] = process.argv;
const edge = spawn('C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe', ['--headless=new', '--remote-debugging-port=9334', '--user-data-dir=' + html + '.prof', 'about:blank'], { stdio: 'ignore' });
const sleep = ms => new Promise(r => setTimeout(r, ms));
let url; for (let i = 0; i < 40 && !url; i++) { try { url = (await (await fetch('http://127.0.0.1:9334/json')).json()).find(x => x.type === 'page')?.webSocketDebuggerUrl; } catch {} await sleep(250); }
const ws = new WebSocket(url); let id = 0; const w = {};
ws.onmessage = e => { const m = JSON.parse(e.data); if (m.id && w[m.id]) { m.error ? w[m.id].rej(new Error(m.error.message)) : w[m.id].res(m.result); } };
await new Promise(r => ws.onopen = r);
const cmd = (method, params = {}) => new Promise((res, rej) => { const i = ++id; w[i] = { res, rej }; ws.send(JSON.stringify({ id: i, method, params })); });
await cmd('Page.enable');
await cmd('Page.navigate', { url: pathToFileURL(html).href }); await sleep(4000);
const { opts } = await import(pathToFileURL(html.replace(/[^/\\]+$/, '') + 'pdfopts.mjs').href);
const r = await cmd('Page.printToPDF', opts);
fs.writeFileSync(out, Buffer.from(r.data, 'base64')); console.log('PDF', out);
ws.close(); edge.kill(); process.exit(0);
