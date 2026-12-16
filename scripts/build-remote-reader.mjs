// Builds wired-reader on another Herdr machine and saves it where the bridge
// looks for readers: .local/readers/<os>-<arch>/wired-reader.
// The machine needs Rust (cargo in PATH or ~/.cargo/bin) and a Unix shell.
// Windows machines with the bridge PC's architecture use the bridge's own reader.
//
// Usage: node scripts/build-remote-reader.mjs <machine>
import { spawn } from 'node:child_process';
import { mkdirSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { join, relative, resolve } from 'node:path';
import { createInterface } from 'node:readline';

const machine = process.argv[2];
if (!machine) {
  console.error('Usage: node scripts/build-remote-reader.mjs <machine>');
  process.exit(1);
}
const root = resolve(import.meta.dirname, '..');
const native = join(root, 'native');
const platforms = {
  'Darwin arm64': 'macos-aarch64',
  'Darwin x86_64': 'macos-x86_64',
  'Linux x86_64': 'linux-x86_64',
  'Linux aarch64': 'linux-aarch64',
  'Linux arm64': 'linux-aarch64',
};

const env = { ...process.env };
delete env.HC_TERMINAL_ID;
const hc = spawn(process.env.HC_PATH || 'hc', ['connect'], {
  env,
  stdio: ['pipe', 'pipe', 'inherit'],
  windowsHide: true,
});
const waiting = new Map();
let nextId = 0;
createInterface({ input: hc.stdout }).on('line', (line) => {
  const message = JSON.parse(line);
  const entry = waiting.get(message.id);
  if (!entry) return;
  waiting.delete(message.id);
  if (message.error) entry.reject(new Error(message.error.message));
  else entry.resolve(message.result);
});

function call(method, params) {
  const id = ++nextId;
  hc.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n');
  return new Promise((resolve, reject) => waiting.set(id, { resolve, reject }));
}

async function run(line, timeout = 60) {
  const result = await call('machine.exec', { on: machine, line, timeout });
  const stdout = Buffer.from(result.stdout ?? '', 'base64');
  if (result.code !== 0 || result.timed_out) {
    const stderr = Buffer.from(result.stderr ?? '', 'base64').toString();
    throw new Error(`${line} failed with code ${result.code}\n${stdout}${stderr}`);
  }
  return { stdout, truncated: result.truncated };
}

function sources(folder) {
  return readdirSync(folder, { withFileTypes: true }).flatMap((entry) => {
    const path = join(folder, entry.name);
    if (entry.isDirectory()) return entry.name === 'target' ? [] : sources(path);
    return [path];
  });
}

try {
  await call('hello', {});
  const name = (await run('uname -sm')).stdout.toString().trim();
  const platform = platforms[name];
  if (!platform) throw new Error(`No reader target for ${name}`);
  const folder = '.wired/build';
  const files = new Map([
    ['Cargo.lock', readFileSync(join(native, 'Cargo.lock'))],
    [
      'Cargo.toml',
      Buffer.from(
        readFileSync(join(native, 'Cargo.toml'), 'utf8').replace(
          /members = \[[^\]]*\]/,
          'members = ["reader"]',
        ),
      ),
    ],
  ]);
  for (const path of sources(join(native, 'reader')))
    files.set(relative(native, path).replaceAll('\\', '/'), readFileSync(path));
  for (const [path, data] of files)
    await call('file.write', {
      on: machine,
      path: `${folder}/${path}`,
      data: data.toString('base64'),
    });
  console.log(`Copied ${files.size} files to ~/${folder} on ${machine}. Building…`);
  await run(
    `cd ${folder} && PATH="$HOME/.cargo/bin:$PATH" cargo build --release --quiet -p wired-reader`,
    600,
  );
  const binary = await run(`cat ${folder}/target/release/wired-reader`);
  if (binary.truncated || binary.stdout.length === 0)
    throw new Error('Could not copy the reader back');
  const target = join(root, '.local', 'readers', platform);
  mkdirSync(target, { recursive: true });
  writeFileSync(join(target, 'wired-reader'), binary.stdout);
  console.log(
    `Saved ${relative(root, join(target, 'wired-reader'))} (${binary.stdout.length} bytes).`,
  );
} finally {
  hc.stdin.end();
}
