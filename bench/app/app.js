const http = require('http');
const body = JSON.stringify({ ok: true, from: 'node' });
http.createServer((req, res) => {
  res.writeHead(200, {
    'Content-Type': 'application/json',
    'Content-Length': Buffer.byteLength(body),
  });
  res.end(body);
}).listen(3000, '127.0.0.1');
