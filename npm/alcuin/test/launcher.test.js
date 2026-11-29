'use strict';

const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { test } = require('node:test');
const zlib = require('node:zlib');

const { cacheRoot, ensure, extract, releaseTarget } = require('../lib/launcher.js');

const LINUX = 'x86_64-unknown-linux-gnu';
const WINDOWS = 'x86_64-pc-windows-msvc';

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
    return { ok: true, status: 200, arrayBuffer: async () => body.buffer.slice(body.byteOffset, body.byteOffset + body.length) };
  };
  return { fetch, calls };
}

function options(overrides) {
  return {
    version: '9.8.7',
    checksums: { [LINUX]: sha256(linuxArchive) },
    platform: 'linux',
    arch: 'x64',
    env: {},
    cacheDir: fs.mkdtempSync(path.join(os.tmpdir(), 'alcuin-npm-')),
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

test('a network error or HTTP failure fails closed', async () => {
  const refused = async () => {
    throw new Error('ECONNREFUSED');
  };
  await assert.rejects(ensure(options({ fetch: refused })), /could not download .*\(ECONNREFUSED\); nothing was run/);
  const missing = async () => ({ ok: false, status: 404 });
  await assert.rejects(ensure(options({ fetch: missing })), /could not download .*\(HTTP 404\)/);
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
  await ensure(options({ fetch, env: { ALCUIN_DOWNLOAD_URL: 'http://127.0.0.1:8000/' } }));
  await ensure(options({ fetch, env: { ALCUIN_DOWNLOAD_URL: 'https://mirror.example/x' } }));
  assert.deepEqual(calls, [
    `http://127.0.0.1:8000/alcuin-${LINUX}.tar.gz`,
    `https://mirror.example/x/alcuin-${LINUX}.tar.gz`,
  ]);
});

test('targets and cache folders follow the platform', () => {
  assert.equal(releaseTarget('linux', 'arm64'), 'aarch64-unknown-linux-gnu');
  assert.equal(releaseTarget('darwin', 'arm64'), 'aarch64-apple-darwin');
  assert.equal(cacheRoot({ LOCALAPPDATA: 'L' }, 'win32', 'H'), path.join('L', 'alcuin', 'npm'));
  assert.equal(cacheRoot({}, 'win32', 'H'), path.join('H', 'AppData', 'Local', 'alcuin', 'npm'));
  assert.equal(cacheRoot({}, 'darwin', 'H'), path.join('H', 'Library', 'Caches', 'alcuin', 'npm'));
  assert.equal(cacheRoot({ XDG_CACHE_HOME: 'X' }, 'linux', 'H'), path.join('X', 'alcuin', 'npm'));
  assert.equal(cacheRoot({}, 'linux', 'H'), path.join('H', '.cache', 'alcuin', 'npm'));
});
