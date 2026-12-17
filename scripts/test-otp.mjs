import { generateKeyPairSync } from 'node:crypto';
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { spawn } from 'node:child_process';
import ssh2 from 'ssh2';

const profile = process.env.NORYN_TEST_PROFILE || 'debug';
if (!['debug', 'release'].includes(profile))
  throw new Error('NORYN_TEST_PROFILE must be debug or release');

// A real localhost SSH server with deterministic second-factor challenges.
// No PAM files, user accounts, sudoers entries or remote hosts are changed.
const directory = await mkdtemp(join(tmpdir(), 'noryn-otp-'));
const hostKey = generateKeyPairSync('rsa', { modulusLength: 2048 }).privateKey.export({
  type: 'pkcs1',
  format: 'pem',
});
const clientKey = generateKeyPairSync('rsa', { modulusLength: 2048 });
const privateKey = clientKey.privateKey.export({ type: 'pkcs1', format: 'pem' });
const allowed = ssh2.utils.parseKey(privateKey);
await writeFile(join(directory, 'client.key'), privateKey, { mode: 0o600 });
const clients = new Set();
function onClient(client) {
  clients.add(client);
  let firstFactor = false;
  let handshakeComplete = false;
  client.on('close', () => clients.delete(client));
  client.on('handshake', () => {
    handshakeComplete = true;
  });
  client.on('error', (error) => {
    if (!handshakeComplete) console.error(`OTP test server handshake: ${error.message}`);
  });
  client.on('authentication', (context) => {
    const mode = context.username;
    const methods =
      firstFactor || ['pam-user', 'multi-user', 'cancel-user', 'bad-user'].includes(mode)
        ? ['keyboard-interactive']
        : mode.startsWith('key-')
          ? ['publickey']
          : ['password'];
    if (mode.startsWith('key-') && context.method === 'publickey') {
      if (
        !context.key.data.equals(allowed.getPublicSSH()) ||
        (context.signature &&
          allowed.verify(context.blob, context.signature, context.hashAlgo) !== true)
      )
        return context.reject();
      if (!context.signature) return context.accept();
      firstFactor = true;
      return context.reject(['keyboard-interactive'], true);
    }
    if (mode === 'password-user' && context.method === 'password') {
      if (context.password !== 'stored-login-password') return context.reject(methods);
      firstFactor = true;
      return context.reject(['keyboard-interactive'], true);
    }
    if (context.method === 'keyboard-interactive' && methods.includes('keyboard-interactive')) {
      const prompts = [];
      const expected = [];
      if (['pam-user', 'multi-user', 'key-pam', 'key-missing'].includes(mode)) {
        prompts.push({ prompt: 'Password: ', echo: false });
        expected.push('stored-login-password');
      }
      if (!['pam-user', 'key-pam', 'key-missing'].includes(mode)) {
        prompts.push({ prompt: 'Verification code: ', echo: false });
        expected.push('123456');
      }
      return context.prompt(
        prompts,
        'Authentication',
        'Enter the current authenticator code.',
        (answers) => {
          if (
            answers.length === expected.length &&
            expected.every((value, i) => answers[i] === value)
          )
            context.accept();
          else context.reject(['keyboard-interactive']);
        },
      );
    }
    context.reject(methods, firstFactor);
  });
}

const servers = [
  { variable: 'NORYN_TEST_OTP_PORT' },
  {
    variable: 'NORYN_TEST_OTP_MODERN_PORT',
    // Require modern algorithms from the OpenSSL backend on every platform.
    algorithms: { kex: ['curve25519-sha256'], serverHostKey: ['rsa-sha2-512'] },
  },
].map(({ variable, algorithms }) => ({
  variable,
  server: new ssh2.Server({ hostKeys: [hostKey], algorithms }, onClient),
}));

try {
  const env = { ...process.env, NORYN_TEST_OTP_KEY: join(directory, 'client.key') };
  for (const { variable, server } of servers) {
    await new Promise((resolve, reject) => {
      server.once('error', reject);
      server.listen(0, '127.0.0.1', resolve);
    });
    env[variable] = String(server.address().port);
  }
  const child = spawn(
    'cargo',
    [
      'test',
      '-p',
      'noryn-core',
      '--test',
      'otp_integration',
      '--locked',
      ...(profile === 'release' ? ['--release'] : []),
      '--',
      '--ignored',
      '--nocapture',
    ],
    {
      stdio: 'inherit',
      env,
    },
  );
  const status = await new Promise((resolve, reject) => {
    child.once('error', reject);
    child.once('exit', (code) => resolve(code ?? 1));
  });
  process.exitCode = status;
} finally {
  for (const client of clients) client.end();
  for (const { server } of servers) {
    await new Promise((resolve) => server.close(resolve));
  }
  await rm(directory, { recursive: true, force: true });
}
