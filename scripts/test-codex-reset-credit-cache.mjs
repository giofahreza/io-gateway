// Real gateway + loopback-only synthetic Wham service. No provider credentials
// or reset operations are used. This exercises the real one-minute scheduler.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const binary = path.resolve(process.env.CODEX_RESET_CREDIT_TEST_GATEWAY_BINARY || path.join(root, 'target/debug/io-gateway'));
const temp = await fs.mkdtemp(path.join(os.tmpdir(), 'io-gateway-credit-cache-'));
const auth = path.join(temp, 'auth');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
let creditCount = 2, creditReads = 0, usageReads = 0, gateway;
const upstream = http.createServer((req, res) => {
  res.setHeader('content-type', 'application/json');
  if (req.url.startsWith('/backend-api/wham/usage')) {
    usageReads++;
    res.end(JSON.stringify({plan_type:'plus',rate_limit:{primary_window:{used_percent:100,reset_after_seconds:3600}}}));
  } else if (req.url.startsWith('/backend-api/wham/rate-limit-reset-credits')) {
    creditReads++;
    res.end(JSON.stringify({available_count:creditCount,credits:Array.from({length:creditCount}, (_, i) => ({
      id:'fixture-credit-'+i, reset_type:'codex_rate_limits',status:'available',
      granted_at:'2026-11-01T00:00:00Z',expires_at:'2027-01-01T00:00:00Z',
    }))}));
  } else if (req.url.startsWith('/backend-api/codex/models')) {
    res.end(JSON.stringify({models:[]}));
  } else { res.writeHead(404); res.end('{}'); }
});
async function eventually(check, timeout, message) {
  const started = Date.now(); let last;
  while (Date.now() - started < timeout) {
    try { if (await check()) return; } catch (error) { last = error; }
    await sleep(1000);
  }
  throw new Error(message + (last ? ': '+last.message : ''));
}
try {
  await fs.mkdir(auth, {mode:0o700});
  await fs.writeFile(path.join(auth, 'codex.json'), JSON.stringify({
    type:'codex',account_id:'fixture-cache-account',label:'Cache fixture',access_token:'synthetic-cache-token',
  }), {mode:0o600});
  upstream.listen(0, '127.0.0.1'); await once(upstream, 'listening');
  const reserver = net.createServer(); reserver.listen(0, '127.0.0.1'); await once(reserver, 'listening');
  const port = reserver.address().port; await new Promise(resolve => reserver.close(resolve));
  const config = path.join(temp, 'config.json');
  await fs.writeFile(config, JSON.stringify({
    listen:'127.0.0.1:'+port,auth_dir:auth,tokens:[],proxy_api_key:'synthetic-proxy-key',
    upstream_base:'http://127.0.0.1:'+upstream.address().port+'/backend-api/codex',
    upstream_connect_timeout_seconds:1,upstream_read_timeout_seconds:2,upstream_first_event_timeout_seconds:2,
  }), {mode:0o600});
  gateway = spawn(binary, ['--config', config], {cwd:temp,stdio:['ignore','ignore','ignore'],env:{...process.env,HTTP_PROXY:'',HTTPS_PROXY:'',ALL_PROXY:'',NO_PROXY:'*'}});
  const base = 'http://127.0.0.1:'+port;
  async function summary() {
    const response = await fetch(base+'/quota.json', {signal:AbortSignal.timeout(2000)});
    if (!response.ok) return undefined;
    return (await response.json()).accounts?.find(a => a.account_id==='fixture-cache-account');
  }
  await eventually(async () => (await summary())?.rate_limit_reset_credits?.available_count===2, 15000, 'initial credits did not load');
  const usageBefore = usageReads;
  creditCount = 1;
  await eventually(async () => (await summary())?.rate_limit_reset_credits?.available_count===1, 130000, 'changed credits remained stale behind the exhausted usage cache');
  assert.equal(usageReads, usageBefore, 'credit refresh should not require a full exhausted usage refresh');
  assert.ok(creditReads >= 2, 'credit endpoint was not independently refreshed');
  console.log('PASS: changed reset-credit balance refreshed while exhausted quota stayed cached; loopback synthetic service only.');
} finally {
  if (gateway && gateway.exitCode===null && gateway.signalCode===null) { gateway.kill('SIGTERM'); await Promise.race([once(gateway,'exit'), sleep(5000)]); if (gateway.exitCode===null && gateway.signalCode===null) gateway.kill('SIGKILL'); }
  await new Promise(resolve => upstream.close(resolve));
  await fs.rm(temp, {recursive:true,force:true});
}
