// Dibuja el icono de CuboHost (un cubo de hierba y tierra con un piloto verde de «encendido»)
// en un PNG de 1024×1024, sin librerías. Luego `tauri icon` saca todos los tamaños.
import { writeFileSync } from 'node:fs';
import { deflateSync } from 'node:zlib';

const N = 1024, cells = 16, k = N / cells;
const img = Buffer.alloc(N * N * 4);
const hex = h => [parseInt(h.slice(1, 3), 16), parseInt(h.slice(3, 5), 16), parseInt(h.slice(5, 7), 16), 255];
function rect(x, y, w, h, col) {
  const c = hex(col);
  for (let py = y * k; py < (y + h) * k; py++) for (let px = x * k; px < (x + w) * k; px++) img.set(c, (py * N + px) * 4);
}
// fondo: cuadrado redondeado oscuro
rect(1, 0, 14, 16, '#23272c'); rect(0, 1, 16, 14, '#23272c');
// cubo: tierra
rect(3, 5, 10, 8, '#8a5a3b');
rect(3, 12, 10, 1, '#6e4630');
rect(12, 5, 1, 8, '#6e4630');
rect(5, 8, 1, 1, '#6e4630'); rect(9, 7, 1, 1, '#6e4630'); rect(7, 10, 1, 1, '#a8744f'); rect(10, 10, 1, 1, '#6e4630');
// hierba arriba, con flecos
rect(3, 3, 10, 2, '#6fbf3f');
rect(3, 3, 10, 1, '#8fd85c');
rect(3, 5, 1, 1, '#5b9c33'); rect(5, 5, 2, 1, '#5b9c33'); rect(8, 5, 1, 2, '#5b9c33'); rect(11, 5, 1, 1, '#5b9c33');
// piloto de encendido
rect(13, 12, 2, 2, '#23272c');
rect(13, 12, 2, 2, '#7dff4a');

function crc32(buf) {
  let c, crc = ~0;
  for (const b of buf) { c = (crc ^ b) & 255; for (let i = 0; i < 8; i++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1; crc = (crc >>> 8) ^ c; }
  return ~crc >>> 0;
}
function chunk(type, data) {
  const len = Buffer.alloc(4); len.writeUInt32BE(data.length);
  const td = Buffer.concat([Buffer.from(type), data]);
  const crc = Buffer.alloc(4); crc.writeUInt32BE(crc32(td));
  return Buffer.concat([len, td, crc]);
}
const ihdr = Buffer.alloc(13);
ihdr.writeUInt32BE(N, 0); ihdr.writeUInt32BE(N, 4); ihdr[8] = 8; ihdr[9] = 6;
const raw = Buffer.alloc((N * 4 + 1) * N);
for (let y = 0; y < N; y++) img.copy(raw, y * (N * 4 + 1) + 1, y * N * 4, (y + 1) * N * 4);
const png = Buffer.concat([Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]), chunk('IHDR', ihdr), chunk('IDAT', deflateSync(raw)), chunk('IEND', Buffer.alloc(0))]);
writeFileSync('src-tauri/icons/source.png', png);
console.log('src-tauri/icons/source.png listo');
