'use strict';

const assert = require('node:assert/strict');
const { spawn, spawnSync } = require('node:child_process');
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { after, test } = require('node:test');
const zlib = require('node:zlib');

const { cacheRoot, ensure, extract, releaseTarget } = require('../lib/launcher.js');

// Every test's folders sit under one temporary folder, removed when the file's tests end.
const TMP = fs.mkdtempSync(path.join(os.tmpdir(), 'alcuin-npm-test-'));
after(() => fs.rmSync(TMP, { recursive: true, force: true }));

const LINUX = 'x86_64-unknown-linux-gnu';
const WINDOWS = 'x86_64-pc-windows-msvc';
// Windows home and LocalAppData folders, so the win32 cache rules see Windows paths on any host.
const WH = 'C:\\Users\\x';
// Not under WH, so a LOCALAPPDATA result cannot pass for the home fallback.
const WL = 'D:\\Cache';

// A ustar archive, gzipped, of [name, contents, type] entries.
function tarGz(entries) {
  const blocks = [];
  for (const [name, contents, type = '0'] of entries) {
    const header = Buffer.alloc(512);
    header.write(name, 0, 100);
    header.write('0000755\0', 100);
    header.write(`${contents.length.toString(8).padStart(11, '0')}\0`, 124);
    header.write(type, 156);
    header.write('ustar\0' + '00', 257);
    blocks.push(header, contents, Buffer.alloc((512 - (contents.length % 512)) % 512));
  }
  blocks.push(Buffer.alloc(1024));
  return zlib.gzipSync(Buffer.concat(blocks));
}

// A pax extended header body holding one record, its length prefix counting itself.
function pax(key, value) {
  const body = ` ${key}=${value}\n`;
  let length = body.length + 1;
  while (String(length).length + Buffer.byteLength(body) !== length) length++;
  return Buffer.from(`${length}${body}`);
}

// A zip archive of [name, contents, options] entries, deflated. Options: unixMode (made on Unix
// with that mode), attributes (MS-DOS attributes) and localName (a different local header name).
function zip(entries) {
  const locals = [];
  const central = [];
  let offset = 0;
  for (const [name, contents, { unixMode, attributes = 0, localName = name } = {}] of entries) {
    const data = zlib.deflateRawSync(contents);
    const nameBuf = Buffer.from(name);
    const localBuf = Buffer.from(localName);
    const local = Buffer.alloc(30);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(8, 8);
    local.writeUInt32LE(data.length, 18);
    local.writeUInt32LE(contents.length, 22);
    local.writeUInt16LE(localBuf.length, 26);
    const entry = Buffer.alloc(46);
    entry.writeUInt32LE(0x02014b50, 0);
    entry.writeUInt16LE(8, 10);
    entry.writeUInt32LE(data.length, 20);
    entry.writeUInt32LE(contents.length, 24);
    entry.writeUInt16LE(nameBuf.length, 28);
    if (unixMode !== undefined) entry[5] = 3;
    entry.writeUInt32LE(((unixMode ?? 0) * 0x10000 + attributes) >>> 0, 38);
    entry.writeUInt32LE(offset, 42);
    locals.push(local, localBuf, data);
    central.push(entry, nameBuf);
    offset += local.length + localBuf.length + data.length;
  }
  const directory = Buffer.concat(central);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(entries.length, 10);
  end.writeUInt32LE(directory.length, 12);
  end.writeUInt32LE(offset, 16);
  return Buffer.concat([...locals, directory, end]);
}

const sha256 = (buf) => crypto.createHash('sha256').update(buf).digest('hex');
const CLI = Buffer.from('cli binary');
const MCP = Buffer.from('mcp binary');
const linuxArchive = tarGz([
  [`alcuin-${LINUX}/`, Buffer.alloc(0), '5'],
  [`alcuin-${LINUX}/alcuin`, CLI],
  [`alcuin-${LINUX}/alcuin-mcp`, MCP],
  [`alcuin-${LINUX}/LICENSE`, Buffer.from('licence')],
]);

// A fetch that serves one archive and records each URL it is asked for.
function fakeFetch(body) {
  const calls = [];
  const fetch = async (url) => {
    calls.push(url);
    return new Response(body, { headers: { 'content-length': String(body.length) } });
  };
  return { fetch, calls };
}

function options(overrides) {
  return {
    version: '9.8.7',
    checksums: { [LINUX]: sha256(linuxArchive) },
    platform: 'linux',
    arch: 'x64',
    glibc: () => '2.39',
    env: {},
    cacheDir: fs.mkdtempSync(path.join(TMP, 'alcuin-npm-')),
    ...overrides,
  };
}

test('a matching archive fills the cache from the release tagged with the package version', async () => {
  const { fetch, calls } = fakeFetch(linuxArchive);
  const opts = options({ fetch });
  const dir = await ensure(opts);
  assert.equal(dir, path.join(opts.cacheDir, '9.8.7', LINUX));
  assert.deepEqual(calls, [`https://github.com/yungSNAT/Alcuin/releases/download/v9.8.7/alcuin-${LINUX}.tar.gz`]);
  assert.deepEqual(fs.readFileSync(path.join(dir, 'alcuin')), CLI);
  assert.deepEqual(fs.readFileSync(path.join(dir, 'alcuin-mcp')), MCP);
  assert.deepEqual(fs.readdirSync(path.join(opts.cacheDir, '9.8.7')), [LINUX]);
});

test('a second run starts from the cache without downloading', async () => {
  const { fetch } = fakeFetch(linuxArchive);
  const opts = options({ fetch });
  const dir = await ensure(opts);
  const offline = async () => {
    throw new Error('offline');
  };
  assert.equal(await ensure({ ...opts, fetch: offline }), dir);
});

test('an incomplete cache folder is replaced, and a complete one left by another run is kept', async () => {
  const { fetch, calls } = fakeFetch(linuxArchive);
  const opts = options({ fetch });
  const dir = path.join(opts.cacheDir, '9.8.7', LINUX);
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, 'alcuin'), 'stale');
  assert.equal(await ensure(opts), dir);
  assert.deepEqual(fs.readFileSync(path.join(dir, 'alcuin')), CLI);
  assert.deepEqual(fs.readdirSync(path.join(opts.cacheDir, '9.8.7')), [LINUX]);

  // A run that finds the cache filled whilst it downloaded keeps the other run's files.
  fs.rmSync(path.join(dir, 'alcuin-mcp'));
  const racing = async (url) => {
    const response = await fetch(url);
    fs.writeFileSync(path.join(dir, 'alcuin-mcp'), 'other run');
    return response;
  };
  assert.equal(await ensure({ ...opts, fetch: racing }), dir);
  assert.equal(fs.readFileSync(path.join(dir, 'alcuin-mcp'), 'utf8'), 'other run');
  assert.deepEqual(fs.readdirSync(path.join(opts.cacheDir, '9.8.7')), [LINUX]);
  assert.equal(calls.length, 2);
});

test('a checksum mismatch fails closed and caches nothing', async () => {
  const { fetch } = fakeFetch(linuxArchive);
  const opts = options({ fetch, checksums: { [LINUX]: 'a'.repeat(64) } });
  await assert.rejects(ensure(opts), /checksum mismatch for alcuin-x86_64-unknown-linux-gnu\.tar\.gz/);
  assert.equal(fs.existsSync(path.join(opts.cacheDir, '9.8.7')), false);
});

test('a missing checksum table fails closed before any download', async () => {
  const { fetch, calls } = fakeFetch(linuxArchive);
  await assert.rejects(ensure(options({ fetch, checksums: {} })), /no checksum for x86_64-unknown-linux-gnu/);
  assert.equal(calls.length, 0);
});

test('an unsupported platform fails closed before any download', async () => {
  const { fetch, calls } = fakeFetch(linuxArchive);
  await assert.rejects(ensure(options({ fetch, platform: 'darwin', arch: 'x64' })), /not darwin x64; build from source/);
  await assert.rejects(ensure(options({ fetch, platform: 'freebsd' })), /not freebsd x64/);
  assert.equal(calls.length, 0);
});

test('a network error or HTTP failure fails closed, naming the cause', async () => {
  // fetch reports every network failure as 'fetch failed' and keeps the reason in its cause.
  const offline = async () => {
    throw new TypeError('fetch failed', { cause: Object.assign(new Error('getaddrinfo ENOTFOUND github.com'), { code: 'ENOTFOUND' }) });
  };
  await assert.rejects(ensure(options({ fetch: offline })), /could not download .*\(ENOTFOUND\); nothing was run/);
  const missing = async () => ({ ok: false, status: 404 });
  await assert.rejects(ensure(options({ fetch: missing })), /could not download .*\(HTTP 404\)/);
});

test('a download is announced, and one declaring more than 256 MiB is refused', async (t) => {
  const log = t.mock.method(console, 'error', () => {});
  const huge = async () => ({ ok: true, status: 200, headers: new Headers({ 'content-length': String(2 ** 40) }) });
  await assert.rejects(ensure(options({ fetch: huge })), /could not download .*\(1099511627776 bytes is more than 268435456\)/);
  assert.match(log.mock.calls[0].arguments[0], /^alcuin npm launcher: downloading https:\/\/github\.com\/.*\.tar\.gz$/);
});

test('an HTTP failure or over-length response cancels its body before refusing', async (t) => {
  t.mock.method(console, 'error', () => {});
  let cancelled = 0;
  const cancellable = () => new ReadableStream({
    cancel() {
      cancelled++;
    },
  });
  const huge = async () => new Response(cancellable(), {
    status: 200,
    headers: { 'content-length': String(2 ** 40) },
  });
  await assert.rejects(ensure(options({ fetch: huge })), /could not download .*\(1099511627776 bytes is more than 268435456\)/);
  assert.equal(cancelled, 1);

  const denied = async () => new Response(cancellable(), { status: 502 });
  await assert.rejects(ensure(options({ fetch: denied })), /could not download .*\(HTTP 502\)/);
  assert.equal(cancelled, 2);

  // Even a failing cancel keeps the primary HTTP or size reason.
  const brokenCancel = async () => ({
    ok: true,
    status: 200,
    headers: new Headers({ 'content-length': String(2 ** 40) }),
    body: {
      async cancel() {
        throw new Error('cancel failed');
      },
    },
  });
  await assert.rejects(ensure(options({ fetch: brokenCancel })), /could not download .*\(1099511627776 bytes is more than 268435456\)/);

  // Missing body or missing cancel method leaves the optional-chaining guard clean.
  const noCancel = async () => ({
    ok: true,
    status: 200,
    headers: new Headers({ 'content-length': String(2 ** 40) }),
    body: {},
  });
  await assert.rejects(ensure(options({ fetch: noCancel })), /could not download .*\(1099511627776 bytes is more than 268435456\)/);
  const noBodyOnHttpError = async () => ({ ok: false, status: 503 });
  await assert.rejects(ensure(options({ fetch: noBodyOnHttpError })), /could not download .*\(HTTP 503\)/);

  // Delayed or never-settling cancellation rejects in bounded stallMs and preserves the primary reason.
  let lateTimer;
  const delayedCancel = async () => ({
    ok: false,
    status: 502,
    body: {
      cancel() {
        return new Promise((_, reject) => {
          lateTimer = setTimeout(() => reject(new Error('late cancel failure')), 500);
          lateTimer.unref?.();
        });
      },
    },
  });
  const delayedStart = Date.now();
  await assert.rejects(ensure(options({ fetch: delayedCancel, stallMs: 25 })), /could not download .*\(HTTP 502\)/);
  assert.ok(Date.now() - delayedStart < 350, 'delayed cancel should not stall refusal');
  clearTimeout(lateTimer);

  const stuckCancel = async () => ({
    ok: true,
    status: 200,
    headers: new Headers({ 'content-length': String(2 ** 40) }),
    body: {
      cancel() {
        return new Promise(() => {});
      },
    },
  });
  const stuckStart = Date.now();
  await assert.rejects(
    ensure(options({ fetch: stuckCancel, stallMs: 25 })),
    /could not download .*\(1099511627776 bytes is more than 268435456\)/,
  );
  assert.ok(Date.now() - stuckStart < 350, 'never-settling cancel should not hang download');
});

test('Linux without glibc 2.39 is refused before any download', async () => {
  const { fetch, calls } = fakeFetch(linuxArchive);
  await assert.rejects(ensure(options({ fetch, glibc: () => undefined })), /need glibc 2\.39 or later; build from source/);
  await assert.rejects(ensure(options({ fetch, glibc: () => '2.35' })), /need glibc 2\.39 or later/);
  assert.equal(calls.length, 0);
  await ensure(options({ fetch, glibc: () => '2.40' }));
});

test('a cache folder that cannot be made stops with a message', async () => {
  const { fetch } = fakeFetch(linuxArchive);
  const file = path.join(fs.mkdtempSync(path.join(TMP, 'alcuin-npm-')), 'file');
  fs.writeFileSync(file, '');
  await assert.rejects(ensure(options({ fetch, cacheDir: path.join(file, 'cache') })), /could not write .*file/);
});

test('the cache folders are private to the user', { skip: process.platform === 'win32' }, async () => {
  const { fetch } = fakeFetch(linuxArchive);
  const opts = options({ fetch });
  const dir = await ensure(opts);
  assert.equal(fs.statSync(path.dirname(dir)).mode & 0o777, 0o700);
});

test('an archive entry that climbs out of its folder is refused and nothing is written', async () => {
  const evil = tarGz([
    [`alcuin-${LINUX}/alcuin`, CLI],
    [`alcuin-${LINUX}/alcuin-mcp`, MCP],
    [`alcuin-${LINUX}/../../evil`, Buffer.from('x')],
  ]);
  const { fetch } = fakeFetch(evil);
  const opts = options({ fetch, checksums: { [LINUX]: sha256(evil) } });
  await assert.rejects(ensure(opts), /unsafe path \(alcuin-x86_64-unknown-linux-gnu\/\.\.\/\.\.\/evil\)/);
  assert.equal(fs.existsSync(path.join(opts.cacheDir, '9.8.7')), false);
  for (const name of ['/etc/passwd', 'C:\\evil', 'c:evil', '\\evil']) {
    assert.throws(() => extract(tarGz([[name, CLI]]), LINUX), /unsafe path/);
  }
});

test('an archive without both binaries is refused', () => {
  assert.throws(() => extract(tarGz([[`alcuin-${LINUX}/alcuin`, CLI]]), LINUX), /no alcuin-mcp/);
  // A link named like a binary is not the binary.
  const linked = tarGz([[`alcuin-${LINUX}/alcuin`, CLI], [`alcuin-${LINUX}/alcuin-mcp`, Buffer.alloc(0), '2']]);
  assert.throws(() => extract(linked, LINUX), /no alcuin-mcp/);
});

test('a damaged archive is refused', async () => {
  const damaged = Buffer.from('not an archive');
  const { fetch } = fakeFetch(damaged);
  await assert.rejects(ensure(options({ fetch, checksums: { [LINUX]: sha256(damaged) } })), /archive is damaged/);
  assert.throws(() => extract(damaged, WINDOWS), /archive is damaged/);
  // A negative size would move the reader backwards for ever.
  const tar = zlib.gunzipSync(tarGz([[`alcuin-${LINUX}/alcuin`, CLI]]));
  tar.write('-0002000\0\0\0\0', 124, 'ascii');
  assert.throws(() => extract(zlib.gzipSync(tar), LINUX), /archive is damaged/);
});

test('the Windows zip is unpacked with .exe names', async () => {
  const archive = zip([
    [`alcuin-${WINDOWS}/`, Buffer.alloc(0)],
    [`alcuin-${WINDOWS}/alcuin.exe`, CLI],
    [`alcuin-${WINDOWS}/alcuin-mcp.exe`, MCP],
  ]);
  const { fetch, calls } = fakeFetch(archive);
  const opts = options({ fetch, platform: 'win32', arch: 'x64', checksums: { [WINDOWS]: sha256(archive) } });
  const dir = await ensure(opts);
  assert.match(calls[0], /alcuin-x86_64-pc-windows-msvc\.zip$/);
  assert.deepEqual(fs.readFileSync(path.join(dir, 'alcuin.exe')), CLI);
  assert.deepEqual(fs.readFileSync(path.join(dir, 'alcuin-mcp.exe')), MCP);
});

test('a pax path and a GNU long name rename the next entry', () => {
  const longDir = `alcuin-${LINUX}`;
  const archive = tarGz([
    ['PaxHeader/a', Buffer.concat([pax('mtime', '1700000000'), pax('path', `${longDir}/alcuin`)]), 'x'],
    ['placeholder', CLI],
    ['././@LongLink', Buffer.from(`${longDir}/alcuin-mcp\0`), 'L'],
    ['truncated', MCP],
  ]);
  assert.deepEqual(extract(archive, LINUX), { alcuin: CLI, 'alcuin-mcp': MCP });
});

test('a pax path is read by its length, and a global or malformed one is refused', () => {
  const dir = `alcuin-${LINUX}`;
  // Read up to its first newline, this path would name the binary.
  const climbing = tarGz([
    ['PaxHeader/a', pax('path', `${dir}/alcuin\n/../../escape`), 'x'],
    ['placeholder', CLI],
    [`${dir}/alcuin-mcp`, MCP],
  ]);
  assert.throws(() => extract(climbing, LINUX), /unsafe path/);
  const global = tarGz([['PaxHeader/g', pax('path', `${dir}/alcuin`), 'g'], ['a', CLI], [`${dir}/alcuin-mcp`, MCP]]);
  assert.throws(() => extract(global, LINUX), /sets a path for every entry/);
  for (const body of ['99 path=x\n', '5 path=x\n', 'x path=x\n', '12 pathonly\n']) {
    const malformed = tarGz([['PaxHeader/a', Buffer.from(body), 'x'], [`${dir}/alcuin`, CLI], [`${dir}/alcuin-mcp`, MCP]]);
    assert.throws(() => extract(malformed, LINUX), /archive is damaged/, body);
  }
  // A global header without a path, as some tar writers add, is ignored.
  const comment = tarGz([['PaxHeader/g', pax('comment', 'x'), 'g'], [`${dir}/alcuin`, CLI], [`${dir}/alcuin-mcp`, MCP]]);
  assert.deepEqual(extract(comment, LINUX), { alcuin: CLI, 'alcuin-mcp': MCP });
});

test('a zip entry must be a regular file whose local name matches', () => {
  const cli = `alcuin-${WINDOWS}/alcuin.exe`;
  const mcp = `alcuin-${WINDOWS}/alcuin-mcp.exe`;
  assert.deepEqual(extract(zip([[cli, CLI, { unixMode: 0o100755 }], [mcp, MCP]]), WINDOWS), { alcuin: CLI, 'alcuin-mcp': MCP });
  const renamed = zip([[cli, CLI], [mcp, MCP, { localName: `alcuin-${WINDOWS}/other.exe` }]]);
  assert.throws(() => extract(renamed, WINDOWS), /archive is damaged/);
  assert.throws(() => extract(zip([[cli, CLI], [mcp, MCP, { unixMode: 0o120777 }]]), WINDOWS), /no alcuin-mcp/);
  assert.throws(() => extract(zip([[cli, CLI], [mcp, MCP, { attributes: 0x10 }]]), WINDOWS), /no alcuin-mcp/);
});

test('ALCUIN_DOWNLOAD_URL must be HTTPS or on this machine', async () => {
  const { fetch, calls } = fakeFetch(linuxArchive);
  await assert.rejects(ensure(options({ fetch, env: { ALCUIN_DOWNLOAD_URL: 'http://mirror.example/x' } })), /must be HTTPS/);
  await assert.rejects(ensure(options({ fetch, env: { ALCUIN_DOWNLOAD_URL: 'not a url' } })), /not a URL/);
  // A user name or password is refused without being printed; a query or fragment would end up
  // before the archive's name.
  const secret = ensure(options({ fetch, env: { ALCUIN_DOWNLOAD_URL: 'https://user:hunter2@mirror.example/x' } }));
  await assert.rejects(secret, (error) => /must not hold a user name, password, query or fragment/.test(error.message)
    && !error.message.includes('hunter2'));
  for (const url of ['https://mirror.example/x?t=1', 'https://mirror.example/x#a']) {
    await assert.rejects(ensure(options({ fetch, env: { ALCUIN_DOWNLOAD_URL: url } })), /must not hold/);
  }
  await ensure(options({ fetch, env: { ALCUIN_DOWNLOAD_URL: 'http://127.0.0.1:8000/' } }));
  await ensure(options({ fetch, env: { ALCUIN_DOWNLOAD_URL: 'https://mirror.example/x' } }));
  assert.deepEqual(calls, [
    `http://127.0.0.1:8000/alcuin-${LINUX}.tar.gz`,
    `https://mirror.example/x/alcuin-${LINUX}.tar.gz`,
  ]);
});

test('a download with no declared length is cut off once it passes 256 MiB', async (t) => {
  t.mock.method(console, 'error', () => {});
  const chunk = new Uint8Array(1024 * 1024);
  let read = 0;
  const endless = async () => ({
    ok: true,
    status: 200,
    headers: new Headers(),
    body: (function* () {
      for (;;) {
        read++;
        yield chunk;
      }
    })(),
  });
  await assert.rejects(ensure(options({ fetch: endless })), /could not download .*\(more than 268435456 bytes\); nothing was run/);
  assert.equal(read, 257);
});

test('a download that stops sending is abandoned, before or after its headers', async (t) => {
  t.mock.method(console, 'error', () => {});
  const stall = (signal) => new Promise((_, reject) => signal.addEventListener('abort', () => reject(signal.reason)));
  const silent = async (url, { signal }) => stall(signal);
  const stalled = async (url, { signal }) => ({
    ok: true,
    status: 200,
    headers: new Headers(),
    body: (async function* () {
      yield new Uint8Array(1);
      await stall(signal);
    })(),
  });
  // Node 20.0 to 20.5 abort a body with a plain AbortError, dropping the reason.
  const plain = async (url, { signal }) => ({
    ok: true,
    status: 200,
    headers: new Headers(),
    body: (async function* () {
      await stall(signal).catch(() => {
        throw new DOMException('This operation was aborted', 'AbortError');
      });
    })(),
  });
  for (const fetch of [silent, stalled, plain]) {
    await assert.rejects(ensure(options({ fetch, stallMs: 20 })), /could not download .*\(no data for 0\.02 s\); nothing was run/);
  }
});

test('the stall timer restarts when the headers arrive', async (t) => {
  t.mock.method(console, 'error', () => {});
  // Each wait is under stallMs and both together are over it; an abort ends either one.
  const pause = (signal) =>
    new Promise((resolve, reject) => {
      setTimeout(resolve, 150);
      signal.addEventListener('abort', () => reject(signal.reason));
    });
  const slow = async (url, { signal }) => {
    await pause(signal);
    return {
      ok: true,
      status: 200,
      headers: new Headers(),
      body: (async function* () {
        await pause(signal);
        yield linuxArchive;
      })(),
    };
  };
  await ensure(options({ fetch: slow, stallMs: 250 }));
});

test('a declared length is read into one buffer of that size, and more than it is refused', async (t) => {
  t.mock.method(console, 'error', () => {});
  // The body reuses one scratch buffer, so a launcher that kept each chunk until the end would
  // hold the archive twice and here would also check the wrong bytes.
  const declared = (body, length) => async () => ({
    ok: true,
    status: 200,
    headers: new Headers({ 'content-length': String(length) }),
    body: (function* () {
      const scratch = new Uint8Array(64);
      for (let at = 0; at < body.length; at += scratch.length) {
        const piece = body.subarray(at, at + scratch.length);
        scratch.set(piece);
        yield scratch.subarray(0, piece.length);
      }
    })(),
  });
  assert.ok(linuxArchive.length > 128);
  const alloc = t.mock.method(Buffer, 'allocUnsafe');
  await ensure(options({ fetch: declared(linuxArchive, linuxArchive.length) }));
  assert.deepEqual(alloc.mock.calls.map((call) => call.arguments[0]).filter((size) => size === linuxArchive.length), [linuxArchive.length]);
  await assert.rejects(ensure(options({ fetch: declared(linuxArchive, 10) })), /could not download .*\(more than the 10 bytes declared\); nothing was run/);
  await assert.rejects(ensure(options({ fetch: declared(linuxArchive.subarray(0, 100), linuxArchive.length) })), new RegExp(`got ${sha256(linuxArchive.subarray(0, 100))}`));
});

test('an encoded body may be longer than its declared length', async (t) => {
  t.mock.method(console, 'error', () => {});
  // fetch decodes the body but keeps the encoded content-length.
  const encoded = async () => ({
    ok: true,
    status: 200,
    headers: new Headers({ 'content-encoding': 'gzip', 'content-length': '10' }),
    body: [linuxArchive],
  });
  await ensure(options({ fetch: encoded }));
});

test('targets and cache folders follow the platform', () => {
  assert.equal(releaseTarget('linux', 'arm64'), 'aarch64-unknown-linux-gnu');
  assert.equal(releaseTarget('darwin', 'arm64'), 'aarch64-apple-darwin');
  const H = path.resolve('H');
  const X = path.resolve('X');
  assert.equal(cacheRoot({ LOCALAPPDATA: WL }, 'win32', WH), path.join(WL, 'alcuin', 'npm'));
  assert.equal(cacheRoot({}, 'win32', WH), path.join(WH, 'AppData', 'Local', 'alcuin', 'npm'));
  assert.equal(cacheRoot({}, 'darwin', H), path.join(H, 'Library', 'Caches', 'alcuin', 'npm'));
  assert.equal(cacheRoot({ XDG_CACHE_HOME: X }, 'linux', H), path.join(X, 'alcuin', 'npm'));
  assert.equal(cacheRoot({}, 'linux', H), path.join(H, '.cache', 'alcuin', 'npm'));
});

test('a relative cache variable is ignored, as the XDG specification says', () => {
  // Otherwise the working folder, such as a cloned repository, could supply what runs.
  const H = path.resolve('H');
  assert.equal(cacheRoot({ XDG_CACHE_HOME: '.cache' }, 'linux', H), path.join(H, '.cache', 'alcuin', 'npm'));
  assert.equal(cacheRoot({ LOCALAPPDATA: 'L' }, 'win32', WH), path.join(WH, 'AppData', 'Local', 'alcuin', 'npm'));
});

test('on Windows a cache folder needs a drive or a network share, not only a leading slash', () => {
  // \foo resolves on the working folder's drive, where a planted cache would run unchecked.
  // C:foo is relative to drive C's working folder, and \\server names no share.
  for (const rootRelative of ['\\foo', '/foo', 'C:foo', '\\\\server']) {
    assert.equal(cacheRoot({ LOCALAPPDATA: rootRelative }, 'win32', WH), path.join(WH, 'AppData', 'Local', 'alcuin', 'npm'));
    assert.throws(() => cacheRoot({}, 'win32', rootRelative), /not an absolute path; set USERPROFILE or LOCALAPPDATA/);
    assert.throws(() => cacheRoot({ LOCALAPPDATA: rootRelative }, 'win32', rootRelative), /set USERPROFILE or LOCALAPPDATA/);
  }
  for (const root of ['C:\\Users\\x', '\\\\server\\share\\x', '\\\\?\\C:\\']) {
    assert.equal(cacheRoot({ LOCALAPPDATA: root }, 'win32', '.'), path.join(root, 'alcuin', 'npm'));
    assert.equal(cacheRoot({}, 'win32', root), path.join(root, 'AppData', 'Local', 'alcuin', 'npm'));
  }
});

test('a POSIX home or cache folder still counts as absolute', { skip: process.platform === 'win32' }, () => {
  assert.equal(cacheRoot({ XDG_CACHE_HOME: '/home/x/c' }, 'linux', '.'), path.join('/home/x/c', 'alcuin', 'npm'));
  assert.equal(cacheRoot({}, 'linux', '/home/x'), path.join('/home/x', '.cache', 'alcuin', 'npm'));
  assert.equal(cacheRoot({}, 'darwin', '/home/x'), path.join('/home/x', 'Library', 'Caches', 'alcuin', 'npm'));
});

test('a relative home folder stops the run unless a cache variable replaces it', () => {
  // HOME= or HOME=. would put the cache, and so what runs, in the working folder.
  for (const home of ['', '.', 'H']) {
    assert.throws(() => cacheRoot({}, 'linux', home), /not an absolute path; set HOME or XDG_CACHE_HOME/);
    assert.throws(() => cacheRoot({ XDG_CACHE_HOME: '.cache' }, 'linux', home), /set HOME or XDG_CACHE_HOME/);
    assert.throws(() => cacheRoot({}, 'darwin', home), /not an absolute path; set HOME to one/);
    assert.throws(() => cacheRoot({}, 'win32', home), /not an absolute path; set USERPROFILE or LOCALAPPDATA/);
  }
  const X = path.resolve('X');
  assert.equal(cacheRoot({ XDG_CACHE_HOME: X }, 'linux', ''), path.join(X, 'alcuin', 'npm'));
  assert.equal(cacheRoot({ XDG_CACHE_HOME: X }, 'linux', '.'), path.join(X, 'alcuin', 'npm'));
  assert.equal(cacheRoot({ LOCALAPPDATA: WL }, 'win32', '.'), path.join(WL, 'alcuin', 'npm'));
});

// A corrupt package.json would stop Node itself before the launcher runs, so this one is missing.
test('a package.json that cannot be read ends with the launcher message, not a stack trace', () => {
  const pkg = fs.mkdtempSync(path.join(TMP, 'alcuin-pkg-'));
  for (const file of ['bin/alcuin.js', 'lib/launcher.js']) {
    fs.mkdirSync(path.join(pkg, path.dirname(file)), { recursive: true });
    fs.copyFileSync(path.join(__dirname, '..', file), path.join(pkg, file));
  }
  const run = spawnSync(process.execPath, [path.join(pkg, 'bin', 'alcuin.js')], { cwd: pkg, encoding: 'utf8' });
  // One line: nothing was started, and Node's require stack and the JavaScript stack are left out.
  assert.equal(run.status, 1);
  assert.equal(run.stderr, "alcuin npm launcher: could not run alcuin (Cannot find module '../package.json').\n");
});

// Runs bin/alcuin.js, and so main, with `run` (spawnSync or spawn) against a cache holding a shell
// script in place of alcuin.
// An interpreter that is not there fails to start as a glibc build does on musl (ENOENT).
// With `home`, the cache is planted as a cloned repository would ship it, under .cache in the
// working folder, and HOME is set to `home` with no XDG_CACHE_HOME.
function runCached(args, bin = 'alcuin.js', { mcpMode = 0o755, mcp = '#!/nonexistent/sh\n', run = spawnSync, home } = {}) {
  const cache = fs.mkdtempSync(path.join(TMP, 'alcuin-npm-'));
  const { version } = require('../package.json');
  const root = home === undefined ? cache : path.join(cache, '.cache');
  const dir = path.join(root, 'alcuin', 'npm', version, releaseTarget(process.platform, process.arch));
  fs.mkdirSync(dir, { recursive: true });
  const exe = process.platform === 'win32' ? '.exe' : '';
  const script = '#!/bin/sh\nprintf "%s\\n" "$@"\n[ "$1" = pipe ] && kill -PIPE $$\n[ "$1" = term ] && kill -TERM $$\n[ "$1" = sleep ] && echo $$ && exec sleep 30\nexit 7\n';
  fs.writeFileSync(path.join(dir, `alcuin${exe}`), script, { mode: 0o755 });
  fs.writeFileSync(path.join(dir, `alcuin-mcp${exe}`), mcp, { mode: mcpMode });
  const env = { ...process.env, XDG_CACHE_HOME: cache, LOCALAPPDATA: cache };
  if (home !== undefined) {
    delete env.XDG_CACHE_HOME;
    env.HOME = home;
  }
  return run(process.execPath, [path.join(__dirname, '..', 'bin', bin), ...args], { env, cwd: cache, encoding: 'utf8' });
}

test('an empty or relative HOME stops the run before a cache in the working folder can run', { skip: process.platform !== 'linux' }, () => {
  for (const home of ['', '.']) {
    const run = runCached(['--flag'], 'alcuin.js', { home });
    assert.equal(run.stdout, '');
    assert.equal(run.status, 1);
    assert.match(run.stderr, /^alcuin npm launcher: the home folder is not an absolute path; set HOME or XDG_CACHE_HOME to one\.\n$/);
  }
});

test('main passes the arguments and exit status through', { skip: process.platform !== 'linux' }, () => {
  const run = runCached(['--flag', 'two words']);
  assert.equal(run.stdout, '--flag\ntwo words\n');
  assert.equal(run.status, 7);
});

test('main ends with 128 plus the signal that ended the binary, even one Node ignores', { skip: process.platform !== 'linux' }, () => {
  const run = runCached(['pipe']);
  assert.equal(run.status, 128 + os.constants.signals.SIGPIPE);
});

test('main dies of the signal that ended the binary when Node would die of it', { skip: process.platform !== 'linux' }, () => {
  for (let i = 0; i < 20; i++) {
    const run = runCached(['term']);
    assert.deepEqual([run.status, run.signal], [null, 'SIGTERM']);
  }
});

test('a binary that cannot start on Linux names the glibc it needs', { skip: process.platform !== 'linux' }, () => {
  const run = runCached([], 'alcuin-mcp.js');
  assert.equal(run.status, 1);
  assert.match(run.stderr, /could not start alcuin-mcp \(.*ENOENT\); the Linux releases need glibc 2\.39 or later\./);
});

test('a binary that cannot start for another reason names no glibc', { skip: process.platform !== 'linux' }, () => {
  // Not executable, as on a noexec cache folder (EACCES).
  const run = runCached([], 'alcuin-mcp.js', { mcpMode: 0o644 });
  assert.equal(run.status, 1);
  assert.match(run.stderr, /could not start alcuin-mcp \(.*EACCES\)\.\n$/);
});

// On Windows spawn throws this failure (EFTYPE) instead of emitting it. On Linux the same file runs
// as an empty shell script, and no file in the cache makes spawn throw there, so this is Windows only.
test('a zero-length binary ends with the same could-not-start line', { skip: process.platform !== 'win32' }, () => {
  const run = runCached([], 'alcuin-mcp.js', { mcp: '' });
  assert.equal(run.status, 1);
  assert.match(run.stderr, /^alcuin npm launcher: could not start alcuin-mcp \(.+\)\.\n$/);
});

test('a SIGTERM sent to the launcher ends the binary, then the launcher of the same signal', { skip: process.platform !== 'linux' }, async () => {
  const launcher = runCached(['sleep'], 'alcuin.js', { run: spawn });
  launcher.stdout.setEncoding('utf8');
  const pid = await new Promise((resolve) => {
    let out = '';
    launcher.stdout.on('data', (chunk) => {
      out += chunk;
      const match = /^sleep\n(\d+)\n/.exec(out);
      if (match) resolve(Number(match[1]));
    });
  });
  const ended = new Promise((resolve) => launcher.on('exit', (code, signal) => resolve([code, signal])));
  launcher.kill('SIGTERM');
  assert.deepEqual(await ended, [null, 'SIGTERM']);
  assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' });
});
