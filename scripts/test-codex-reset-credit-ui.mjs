import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';

const source = fs.readFileSync(new URL('../src/main.rs', import.meta.url), 'utf8');
function definition(name) {
  const start = source.search(new RegExp(`      (?:async )?function ${name}\\(`));
  assert.ok(start >= 0, `missing dashboard function ${name}`);
  const end = source.indexOf('\n      }', start);
  assert.ok(end >= 0, `missing dashboard function end ${name}`);
  return source.slice(start, end + '\n      }'.length);
}
function environment() {
  const context = vm.createContext({
    accountLabel: () => 'Fixture account', accountDetailStateKey: () => 'fixture',
    detailToggleAttrs: () => '', jsString: JSON.stringify,
    compactMiddle: value => value, formatDashboardDateTime: value => value,
  });
  new vm.Script(['escapeHtml', 'formatResetCreditExpiry', 'resetCreditDisplayName', 'renderCodexResetCredits']
    .map(definition).join('\n')).runInContext(context);
  return context;
}
const account = {account_id:'fixture-account', file_name:'fixture.json', enabled:true};
const summary = {available_count:1, credits:[{id:'remaining-credit',status:'available',expires_at:'2030-01-01T00:00:00Z'}]};

test('an unresolved Codex reset is visible and blocks another redemption until reviewed', () => {
  const context = environment();
  const html = context.renderCodexResetCredits(account, {
    rate_limit_reset_credits:summary,
    reset_credit_blocking_action:{id:'action-one',state:'manual_review',updated_at:'today'},
  });
  assert.match(html, /outcome is unknown/);
  assert.match(html, /Mark reviewed/);
  assert.doesNotMatch(html, />Reset limit<\/button>/);
  const available = context.renderCodexResetCredits(account, {rate_limit_reset_credits:summary});
  assert.match(available, />Reset limit<\/button>/);
});

test('submitted resets and an unavailable ledger cannot be acknowledged or redeemed', () => {
  const context = environment();
  for (const extra of [
    {reset_credit_blocking_action:{id:'action',state:'submitted',updated_at:'today'}},
    {reset_credit_action_unavailable:true},
  ]) {
    const html = context.renderCodexResetCredits(account, {rate_limit_reset_credits:summary, ...extra});
    assert.doesNotMatch(html, /Mark reviewed/);
    assert.doesNotMatch(html, />Reset limit<\/button>/);
  }
});

test('review confirmation invokes only the review endpoint and refreshes the view', async () => {
  const calls = [];
  let confirm;
  let refreshed = false;
  const context = vm.createContext({
    openCredentialActionConfirm: options => { confirm = options; },
    adminFetch: async (url, options) => {
      calls.push({url, options}); return {json:async()=>({ok:true,message:'Review recorded'})};
    },
    notify: () => {}, invalidateDashboardSnapshot: () => {},
    refreshDashboardSnapshot: async () => ({}), renderDashboardSnapshot: () => { refreshed = true; },
  });
  new vm.Script(definition('reviewCodexReset')).runInContext(context);
  context.reviewCodexReset('codex:account_id:fixture-account', 'action-one');
  assert.match(confirm.message, /outcome remains unknown/);
  await confirm.run();
  assert.equal(calls.length, 1);
  assert.equal(calls[0].url, '/admin/codex/reset-credit-review');
  assert.deepEqual(JSON.parse(calls[0].options.body), {account_key:'codex:account_id:fixture-account',action_id:'action-one'});
  assert.equal(refreshed, true);
});

test('a deferred manual reset can retry only its original credit', () => {
  const context = environment();
  const credits = {available_count:2,credits:[
    {id:'original',status:'available'}, {id:'other',status:'available'},
  ]};
  const html = context.renderCodexResetCredits(account, {
    rate_limit_reset_credits:credits,
    reset_credit_blocking_action:{id:'action',state:'deferred',trigger:'manual',credit_id:'original'},
  });
  assert.match(html, /retry the same credit/);
  assert.equal((html.match(/>Reset limit<\/button>/g) || []).length, 1);
  assert.match(html, /redeemUsageReset\([^\n]*original/);
  const automatic = context.renderCodexResetCredits(account, {
    rate_limit_reset_credits:credits,
    reset_credit_blocking_action:{id:'action',state:'deferred',trigger:'automatic',credit_id:'original'},
  });
  assert.doesNotMatch(automatic, />Reset limit<\/button>/);
});
