'use strict';

// Runs the alcuin or alcuin-mcp release binary. The first run downloads the release archive for
// this platform from the GitHub release whose tag matches this package's version, checks its
// SHA-256 against checksums.json (written into the package at release time, never fetched) and
// keeps both binaries in a per-user cache; later runs start them from there.

const { spawn } = require('node:child_process');
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const zlib = require('node:zlib');

const TARGETS = {
  'linux x64': 'x86_64-unknown-linux-gnu',
  'linux arm64': 'aarch64-unknown-linux-gnu',
  'darwin arm64': 'aarch64-apple-darwin',
  'win32 x64': 'x86_64-pc-windows-msvc',
};
const BINARIES = ['alcuin', 'alcuin-mcp'];
const GUIDE = 'https://github.com/yungSNAT/Alcuin/blob/main/docs/install.md';

class LauncherError extends Error {}

function releaseTarget(platform, arch) {
  const target = TARGETS[`${platform} ${arch}`];
  if (!target) {
    throw new LauncherError(
      `releases are built for Linux (x64, arm64), macOS (arm64) and Windows (x64), not ${platform} ${arch}; build from source instead (${GUIDE}#from-source).`,
    );
  }
  return target;
}

// A relative value is ignored, as the XDG specification says, and a relative home folder (HOME=
// or HOME=.) stops the run when it is used: either would let the working folder supply what runs.
// On Windows a path needs a drive or share as well, as \foo resolves on the working folder's drive.
function cacheRoot(env, platform, home) {
  const rooted =
    platform === 'win32'
      ? (value) => path.win32.isAbsolute(value) && path.win32.parse(value).root.length > 1
      : path.isAbsolute;
  const absolute = (value) => (value && rooted(value) ? value : undefined);
  const underHome = (variables, ...parts) => {
    if (!absolute(home)) throw new LauncherError(`the home folder is not an absolute path; set ${variables} to one.`);
    return path.join(home, ...parts);
  };
  if (platform === 'win32') {
    return path.join(
      absolute(env.LOCALAPPDATA) ?? underHome('USERPROFILE or LOCALAPPDATA', 'AppData', 'Local'),
      'alcuin',
      'npm',
    );
  }
  if (platform === 'darwin') return path.join(underHome('HOME', 'Library', 'Caches'), 'alcuin', 'npm');
  return path.join(absolute(env.XDG_CACHE_HOME) ?? underHome('HOME or XDG_CACHE_HOME', '.cache'), 'alcuin', 'npm');
}

// The archive's checksum comes from this package, so a mirror cannot change what runs; it must
// still be HTTPS unless it is on this machine.
function downloadBase(env, version) {
  const mirror = env.ALCUIN_DOWNLOAD_URL;
  if (!mirror) return `https://github.com/yungSNAT/Alcuin/releases/download/v${version}`;
  let url;
  try {
    url = new URL(mirror);
  } catch {
    throw new LauncherError('ALCUIN_DOWNLOAD_URL is not a URL.');
  }
  // Refused without echoing the value, which may hold a password; a query or fragment would sit
  // before the archive's name.
  if (url.username || url.password || url.search || url.hash) {
    throw new LauncherError('ALCUIN_DOWNLOAD_URL must not hold a user name, password, query or fragment.');
  }
  const loopback = ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname);
  if (url.protocol !== 'https:' && !(url.protocol === 'http:' && loopback)) {
    throw new LauncherError('ALCUIN_DOWNLOAD_URL must be HTTPS, or HTTP on this machine.');
  }
  let base = mirror;
  while (base.endsWith('/')) base = base.slice(0, -1);
  return base;
}

function cString(buf, start, length) {
  const field = buf.subarray(start, start + length);
  const end = field.indexOf(0);
  return field.toString('utf8', 0, end === -1 ? field.length : end);
}

const damaged = () => new LauncherError('the archive is damaged; nothing was run.');

// Reads pax records ('<length> <key>=<value>\n') by their declared lengths, as a value may
// hold a newline.
function paxRecords(data) {
  const records = new Map();
  let at = 0;
  while (at < data.length) {
    const space = data.indexOf(0x20, at);
    const length = Number(data.toString('ascii', at, space));
    if (space === -1 || !Number.isSafeInteger(length) || length <= space - at + 1 || at + length > data.length
      || data[at + length - 1] !== 0x0a) {
      throw damaged();
    }
    const record = data.toString('utf8', space + 1, at + length - 1);
    const equals = record.indexOf('=');
    if (equals === -1) throw damaged();
    records.set(record.slice(0, equals), record.slice(equals + 1));
    at += length;
  }
  return records;
}

// Yields { name, file, read } for each tar entry; a pax 'path' or GNU long name renames the next.
function* tarEntries(buf) {
  let offset = 0;
  let nextName = null;
  while (offset + 512 <= buf.length && buf[offset] !== 0) {
    const header = buf.subarray(offset, offset + 512);
    const size = Number.parseInt(cString(header, 124, 12).trim() || '0', 8);
    if (!Number.isSafeInteger(size) || size < 0 || offset + 512 + size > buf.length) {
      throw damaged();
    }
    const data = buf.subarray(offset + 512, offset + 512 + size);
    offset += 512 + Math.ceil(size / 512) * 512;
    const type = String.fromCharCode(header[156]);
    if (type === 'x' || type === 'g') {
      const path = paxRecords(data).get('path');
      if (path !== undefined && type === 'g') {
        throw new LauncherError('the archive sets a path for every entry; nothing was run.');
      }
      if (path !== undefined) nextName = path;
      continue;
    }
    if (type === 'L') {
      nextName = cString(data, 0, data.length);
      continue;
    }
    const prefix = cString(header, 257, 6) === 'ustar' ? cString(header, 345, 155) : '';
    const name = nextName ?? (prefix ? `${prefix}/${cString(header, 0, 100)}` : cString(header, 0, 100));
    nextName = null;
    yield { name, file: type === '0' || type === '\0', read: () => data };
  }
}

function* zipEntries(buf) {
  let eocd = -1;
  for (let i = buf.length - 22; i >= Math.max(0, buf.length - 22 - 0xffff); i--) {
    if (buf.readUInt32LE(i) === 0x06054b50) {
      eocd = i;
      break;
    }
  }
  if (eocd === -1) throw damaged();
  let p = buf.readUInt32LE(eocd + 16);
  for (let n = buf.readUInt16LE(eocd + 10); n > 0; n--) {
    if (p + 46 > buf.length || buf.readUInt32LE(p) !== 0x02014b50) throw damaged();
    const method = buf.readUInt16LE(p + 10);
    const compressed = buf.readUInt32LE(p + 20);
    const size = buf.readUInt32LE(p + 24);
    const nameLength = buf.readUInt16LE(p + 28);
    const local = buf.readUInt32LE(p + 42);
    const nameBytes = buf.subarray(p + 46, p + 46 + nameLength);
    const name = nameBytes.toString('utf8');
    // A regular file has no directory attribute and, when made on Unix, a regular-file mode.
    const attributes = buf.readUInt32LE(p + 38);
    const mode = buf[p + 5] === 3 ? attributes >>> 16 : 0;
    const file = !name.endsWith('/') && !(attributes & 0x10) && (mode === 0 || (mode & 0o170000) === 0o100000);
    p += 46 + nameLength + buf.readUInt16LE(p + 30) + buf.readUInt16LE(p + 32);
    const read = () => {
      if (local + 30 > buf.length || buf.readUInt32LE(local) !== 0x04034b50) throw damaged();
      const localName = buf.subarray(local + 30, local + 30 + buf.readUInt16LE(local + 26));
      if (!localName.equals(nameBytes)) throw damaged();
      const start = local + 30 + localName.length + buf.readUInt16LE(local + 28);
      const raw = buf.subarray(start, start + compressed);
      const data = method === 8 ? zlib.inflateRawSync(raw) : method === 0 ? raw : null;
      if (!data || data.length !== size) throw damaged();
      return data;
    };
    yield { name, file, read };
  }
}

// Returns the 2 binaries from alcuin-<target>/, refusing an archive with any entry that is
// absolute or climbs out of its folder.
function extract(buf, target) {
  const windows = target.endsWith('windows-msvc');
  const entries = windows ? zipEntries(buf) : tarEntries(zlib.gunzipSync(buf));
  const wanted = new Map(BINARIES.map((bin) => [`alcuin-${target}/${bin}${windows ? '.exe' : ''}`, bin]));
  const found = {};
  for (const entry of entries) {
    const parts = entry.name.split(/[\\/]/);
    if (/^([\\/]|[A-Za-z]:)/.test(entry.name) || parts.includes('..')) {
      throw new LauncherError(`the archive holds an unsafe path (${entry.name}); nothing was run.`);
    }
    const bin = wanted.get(parts.filter((part) => part && part !== '.').join('/'));
    if (bin && entry.file) found[bin] = entry.read();
  }
  for (const bin of BINARIES) {
    if (!found[bin]) throw new LauncherError(`the archive has no ${bin}; nothing was run.`);
  }
  return found;
}

const MAX_ARCHIVE = 256 * 1024 * 1024;
const STALL_MS = 60 * 1000;

// Best-effort cancellation bounded by the download stall timer so a slow or stuck stream cannot
// hang the refusal or overwrite its HTTP/size error.
async function cancelBody(response, signal) {
  const pending = Promise.resolve().then(() => response.body?.cancel?.());
  let onAbort;
  try {
    await Promise.race([
      pending.catch(() => {}),
      new Promise((resolve) => {
        onAbort = resolve;
        signal.addEventListener('abort', onAbort, { once: true });
      }),
    ]);
  } finally {
    signal.removeEventListener('abort', onAbort);
  }
}

// A declared length is read into one buffer of that size, so the archive is held once; without
// one the cap counts the bytes read. A download that sends nothing for stallMs is abandoned,
// before or after its headers.
async function download(url, fetchImpl, stallMs = STALL_MS) {
  console.error(`alcuin npm launcher: downloading ${url}`);
  const controller = new AbortController();
  let timer;
  let refused;
  const wait = () => {
    clearTimeout(timer);
    timer = setTimeout(() => controller.abort(new Error(`no data for ${stallMs / 1000} s`)), stallMs);
  };
  try {
    wait();
    const response = await fetchImpl(url, { signal: controller.signal });
    wait();
    if (!response.ok) {
      refused = `HTTP ${response.status}`;
      await cancelBody(response, controller.signal);
      throw new Error(refused);
    }
    const length = Number(response.headers.get('content-length'));
    if (length > MAX_ARCHIVE) {
      refused = `${length} bytes is more than ${MAX_ARCHIVE}`;
      await cancelBody(response, controller.signal);
      throw new Error(refused);
    }
    // fetch decodes an encoded body but keeps its encoded length, so that body takes the counted path.
    const archive = length > 0 && !response.headers.get('content-encoding') ? Buffer.allocUnsafe(length) : null;
    const chunks = [];
    let total = 0;
    for await (const chunk of response.body) {
      wait();
      if (archive) {
        if (total + chunk.length > length) throw new Error(`more than the ${length} bytes declared`);
        archive.set(chunk, total);
      } else {
        if (total + chunk.length > MAX_ARCHIVE) throw new Error(`more than ${MAX_ARCHIVE} bytes`);
        chunks.push(chunk);
      }
      total += chunk.length;
    }
    return archive ? archive.subarray(0, total) : Buffer.concat(chunks);
  } catch (error) {
    // Node 20.0 to 20.5 abort a body with a plain AbortError, so a stall is named from the signal;
    // fetch keeps a network failure's reason (ENOTFOUND, ECONNREFUSED) in its cause.
    const reason = refused
      ?? (controller.signal.aborted
        ? controller.signal.reason.message
        : (error.cause?.code ?? error.cause?.message ?? error.message));
    throw new LauncherError(`could not download ${url} (${reason}); nothing was run.`);
  } finally {
    clearTimeout(timer);
  }
}

// Returns the cache folder holding both binaries for this release and platform, downloading and
// checking them first if it is not complete.
async function ensure({ version, checksums, platform, arch, glibc, env, cacheDir, fetch: fetchImpl, stallMs }) {
  const target = releaseTarget(platform, arch);
  const exe = platform === 'win32' ? '.exe' : '';
  const dir = path.join(cacheDir, version, target);
  // The cache is the user's own files, trusted like the rest of their home folder: later runs
  // start it without re-checking, as anything able to write there could change what runs anyway.
  const complete = () => BINARIES.every((bin) => fs.existsSync(path.join(dir, bin + exe)));
  if (complete()) return dir;

  // The Linux builds link glibc 2.39; on musl or an older glibc they would download and then fail
  // to start with a misleading 'not found'.
  if (platform === 'linux') {
    const [major, minor] = (glibc() ?? '0.0').split('.').map(Number);
    if (major < 2 || (major === 2 && minor < 39)) {
      throw new LauncherError(`the Linux releases need glibc 2.39 or later; build from source instead (${GUIDE}#from-source).`);
    }
  }
  const expected = checksums[target];
  if (!/^[0-9a-f]{64}$/.test(expected ?? '')) {
    throw new LauncherError(`this package has no checksum for ${target}; install alcuin-${version}.tgz from a GitHub release.`);
  }
  const archive = `alcuin-${target}${exe ? '.zip' : '.tar.gz'}`;
  const buf = await download(`${downloadBase(env, version)}/${archive}`, fetchImpl, stallMs);
  const actual = crypto.createHash('sha256').update(buf).digest('hex');
  if (actual !== expected) {
    throw new LauncherError(`checksum mismatch for ${archive} (expected ${expected}, got ${actual}); nothing was run.`);
  }
  let files;
  try {
    files = extract(buf, target);
  } catch (error) {
    if (error instanceof LauncherError) throw error;
    throw new LauncherError(`the archive is damaged (${error.message}); nothing was run.`);
  }

  // Write beside the cache folder and rename, so a run cut short never leaves half a cache. The
  // folders are the user's alone, as later runs start what is in them without checking it.
  let staging;
  try {
    fs.mkdirSync(path.dirname(dir), { recursive: true, mode: 0o700 });
    staging = fs.mkdtempSync(`${dir}.partial-`);
    for (const bin of BINARIES) {
      fs.writeFileSync(path.join(staging, bin + exe), files[bin], { mode: 0o755 });
    }
    try {
      fs.renameSync(staging, dir);
    } catch {
      // Another run may have filled the cache first; otherwise replace what is there. 2 first
      // runs that both found it incomplete can still race: one's rmSync can remove the pair the
      // other has just renamed in (on Windows it fails on the other's running .exe). Closing that
      // needs a lock; the next run finds the folder incomplete and fills it again.
      if (complete()) return dir;
      fs.rmSync(dir, { recursive: true, force: true });
      fs.renameSync(staging, dir);
    }
  } catch (error) {
    if (!complete()) throw new LauncherError(`could not write ${dir} (${error.message}).`);
  } finally {
    if (staging) fs.rmSync(staging, { recursive: true, force: true });
  }
  return dir;
}

function readChecksums() {
  try {
    return JSON.parse(fs.readFileSync(path.join(__dirname, '..', 'checksums.json'), 'utf8'));
  } catch {
    return {};
  }
}

// The bin entry point: exits with the binary's status, or 1 with a message.
async function main(bin) {
  let stage = 'run';
  try {
    const { version } = require('../package.json');
    const dir = await ensure({
      version,
      checksums: readChecksums(),
      platform: process.platform,
      arch: process.arch,
      glibc: () => process.report.getReport().header.glibcVersionRuntime,
      env: process.env,
      cacheDir: cacheRoot(process.env, process.platform, os.homedir()),
      fetch: globalThis.fetch,
    });
    // A terminal's Ctrl+C reaches the child too, so wait for it to exit instead of dying first. A
    // SIGINT sent to the launcher's pid alone is not passed on; SIGTERM and SIGHUP are, except on
    // Windows, which delivers no SIGTERM: a forced end of the launcher there leaves the binary
    // running until its input closes. The handlers go in before the spawn, in the same tick, so
    // no signal falls between the two.
    let child;
    process.on('SIGINT', () => {});
    for (const signal of ['SIGTERM', 'SIGHUP']) process.on(signal, () => child.kill(signal));
    stage = 'start';
    child = spawn(path.join(dir, bin + (process.platform === 'win32' ? '.exe' : '')), process.argv.slice(2), {
      stdio: 'inherit',
    });
    child.on('error', (error) => {
      // A cache filled on another system (a shared home) skips the glibc check in ensure: on musl
      // the glibc loader is missing (ENOENT), whereas an older glibc's loader names the version.
      const glibc =
        process.platform === 'linux' && error.code === 'ENOENT' ? '; the Linux releases need glibc 2.39 or later' : '';
      console.error(`alcuin npm launcher: could not start ${bin} (${error.message})${glibc}.`);
      process.exit(1);
    });
    child.on('exit', (code, signal) => {
      if (signal) {
        process.removeAllListeners(signal);
        process.kill(process.pid, signal);
        // Node ignores some signals (SIGPIPE) and handles others itself (SIGUSR1).
        process.exit(128 + os.constants.signals[signal]);
      } else {
        process.exit(code);
      }
    });
  } catch (error) {
    // spawn throws some start failures (EFTYPE on Windows) instead of emitting them, and
    // os.homedir throws when there is no home folder.
    // Only the first line: a failed require adds its require stack.
    const message =
      error instanceof LauncherError ? error.message : `could not ${stage} ${bin} (${error.message.split('\n')[0]}).`;
    console.error(`alcuin npm launcher: ${message}`);
    process.exit(1);
  }
}

module.exports = { cacheRoot, ensure, extract, main, releaseTarget };
