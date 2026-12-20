// Saca capturas de la app de prueba con Edge sin ventana (CDP).
import { spawn } from 'child_process';
import fs from 'fs';
const OUT = process.argv[2];
fs.mkdirSync(OUT, { recursive: true });
const edge = spawn('C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
  ['--headless=new', '--remote-debugging-port=9333', '--user-data-dir=' + OUT + '/../edgeprof', '--hide-scrollbars=false', 'about:blank'], { stdio: 'ignore' });
const sleep = ms => new Promise(r => setTimeout(r, ms));
let ws, id = 0; const wait = {};
async function connect() {
  for (let i = 0; i < 40; i++) {
    try { const l = await (await fetch('http://127.0.0.1:9333/json')).json(); const p = l.find(x => x.type === 'page'); if (p) return p.webSocketDebuggerUrl; } catch {}
    await sleep(250);
  }
  throw new Error('Edge no responde');
}
const cmd = (method, params = {}) => new Promise((res, rej) => { const i = ++id; wait[i] = { res, rej }; ws.send(JSON.stringify({ id: i, method, params })); });
const js = async (expr) => { const r = await cmd('Runtime.evaluate', { expression: `(async()=>{${expr}})()`, awaitPromise: true, returnByValue: true }); if (r.exceptionDetails) throw new Error(JSON.stringify(r.exceptionDetails).slice(0, 400)); return r.result.value; };
async function size(w, h, mobile = false) { await cmd('Emulation.setDeviceMetricsOverride', { width: w, height: h, deviceScaleFactor: 1.5, mobile }); }
async function shot(name, setup, wait_ms = 2200, clip) {
  if (clip) await size(1280, 3000);
  await js(setup); await sleep(wait_ms);
  let opt = { format: 'png' };
  if (clip) { await js('document.querySelector("main").scrollTop=0'); await sleep(300); const r = JSON.parse(await js(`const e=${JSON.stringify(clip)}.split('|'); let el=document.querySelector(e[0]); if(e[1]) el=[...document.querySelectorAll(e[0])].find(x=>x.textContent.includes(e[1])); const b=el.getBoundingClientRect(); return JSON.stringify({x:b.x-8,y:b.y-8,width:b.width+16,height:b.height+16,scale:1});`)); opt.clip = r; }
  const r = await cmd('Page.captureScreenshot', opt);
  if (clip) await size(1280, 800);
  fs.writeFileSync(`${OUT}/${name}.png`, Buffer.from(r.data, 'base64')); console.log('ok', name);
}
const S = 'await new Promise(r=>setTimeout(r,300));';
const tab = (t, extra = '') => `select('prueba-fake'); for(let i=0;i<40 && !(st.cur && st.cur.id==='prueba-fake');i++) await new Promise(r=>setTimeout(r,150)); st.tab='${t}'; renderTabs(); renderTab(); await new Promise(r=>setTimeout(r,1800)); document.querySelector('main').scrollTop=0; ${extra}`;
const scrollTo = sel => `const el=document.querySelector('${sel}'); if(el){ const m=document.querySelector('main'); m.scrollTop = el.getBoundingClientRect().top + m.scrollTop - 90; }`;

ws = new WebSocket(await connect());
ws.onmessage = e => { const m = JSON.parse(e.data); if (m.id && wait[m.id]) { m.error ? wait[m.id].rej(new Error(m.error.message)) : wait[m.id].res(m.result); delete wait[m.id]; } };
await new Promise(r => ws.onopen = r);
await cmd('Page.enable'); await cmd('Runtime.enable');
await size(1280, 800);
await cmd('Page.navigate', { url: 'http://127.0.0.1:8765/' }); await sleep(3000);

const list = JSON.parse(fs.readFileSync(process.argv[3], 'utf8'));
for (const s of list) {
  if (s.size) await size(...s.size);
  let setup = s.tab ? tab(s.tab, s.scroll ? scrollTo(s.scroll) : '') : s.js;
  if (s.after) setup += s.after;
  try { await shot(s.name, setup, s.wait || 2200, s.clip); } catch (e) { console.log('FALLO', s.name, e.message); }
}
ws.close(); edge.kill(); process.exit(0);
