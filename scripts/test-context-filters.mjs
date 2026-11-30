import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';

const source = fs.readFileSync(new URL('../src/main.rs', import.meta.url), 'utf8');
function definition(name) {
  const start = source.search(new RegExp(`      (?:async )?function ${name}\\(`));
  assert.ok(start >= 0, `missing ${name}`);
  const end = source.indexOf('\n      }', start);
  return source.slice(start, end + '\n      }'.length);
}
const plain = value => JSON.parse(JSON.stringify(value));

function filterEnvironment() {
  let changes = 0;
  const error = {textContent: ''};
  const context = vm.createContext({
    URLSearchParams,
    contextFilters:{provider:[], account_key:[], api_key_id:[], model:[]},
    document:{getElementById:()=>error},
    contextSelectionsChanged:()=>{changes++;},
  });
  new vm.Script(['contextFilterSelected','contextFilterParams','removeContextFilter','selectContextFilter'].map(definition).join('\n')).runInContext(context);
  return {context, error, changes:()=>changes};
}

test('multi-select preserves provider identity and removing a provider removes its dependent pills', () => {
  const {context, changes} = filterEnvironment();
  context.selectContextFilter('account_key','shared','codex');
  context.selectContextFilter('account_key','shared','gemini');
  context.selectContextFilter('model','same-model','codex');
  context.selectContextFilter('model','same-model','gemini');
  context.selectContextFilter('api_key_id','key,one','');
  context.selectContextFilter('api_key_id','key-two','');
  assert.deepEqual(plain(context.contextFilters.provider), [{value:'codex',provider:''},{value:'gemini',provider:''}]);
  assert.equal(context.contextFilters.account_key.length, 2);
  assert.equal(context.contextFilters.model.length, 2);
  context.removeContextFilter('provider', 0);
  assert.deepEqual(plain(context.contextFilters.account_key), [{value:'shared',provider:'gemini'}]);
  assert.deepEqual(plain(context.contextFilters.model), [{value:'same-model',provider:'gemini'}]);
  assert.equal(context.contextFilters.api_key_id.length, 2);
  assert.equal(changes(), 7);
});

test('query serialization retains arbitrary identifiers and omits models only from option requests', () => {
  const {context} = filterEnvironment();
  context.selectContextFilter('account_key','account,one','codex');
  context.selectContextFilter('model','model,one','codex');
  context.selectContextFilter('api_key_id','key,one','');
  const chart = context.contextFilterParams(true);
  assert.deepEqual(JSON.parse(chart.get('account_options')), [{provider:'codex',value:'account,one'}]);
  assert.deepEqual(JSON.parse(chart.get('model_options')), [{provider:'codex',value:'model,one'}]);
  assert.deepEqual(JSON.parse(chart.get('api_key_ids')), ['key,one']);
  assert.equal(context.contextFilterParams(false).has('model_options'), false);
});

test('date changes apply immediately when valid and reject intervals over 30 days', () => {
  const elements = {contextStart:{value:'2026-01-01T00:00'},contextEnd:{value:'2026-01-02T00:00'},contextFilterError:{textContent:''},contextDateSummary:{textContent:''}};
  let updates = 0;
  const context = vm.createContext({
    Date, Number, contextDates:null,
    document:{getElementById:id=>elements[id]},
    contextDateLabel:()=> 'chosen dates', refreshContextChart:()=>{updates++;},
  });
  new vm.Script(definition('applyContextDates')).runInContext(context);
  context.applyContextDates();
  assert.equal(updates, 1);
  assert.equal(elements.contextDateSummary.textContent, 'chosen dates');
  const before = plain(context.contextDates);
  elements.contextEnd.value = '2026-02-03T00:00';
  context.applyContextDates();
  assert.deepEqual(plain(context.contextDates), before);
  assert.match(elements.contextFilterError.textContent, /30 days/);
  assert.equal(updates, 1);
});

test('context summary shows exact filtered totals rather than rounded compact numbers', () => {
  const summary={textContent:''};
  const context=vm.createContext({
    contextDateLabel:()=> 'Last 24 hours',
    document:{getElementById:()=>summary},
    formatNumber:value=>Number(value||0).toLocaleString('en-US'),
  });
  new vm.Script(['sumBucketField','updateContextSummary'].map(definition).join('\n')).runInContext(context);
  context.updateContextSummary([{input_tokens:1234567,output_tokens:2,cache_tokens:3,reasoning_tokens:4}]);
  assert.match(summary.textContent,/1,234,567 input/);
  context.updateContextSummary([{input_tokens:1234568,output_tokens:2,cache_tokens:3,reasoning_tokens:4}]);
  assert.match(summary.textContent,/1,234,568 input/);
});

test('overview uses lifetime snapshot counters independently of context selections', () => {
  const values = {};
  const context = vm.createContext({
    dashboardState:{totalRequests:10000,totalErrors:27,totalInputTokens:1234567,totalOutputTokens:3000},
    allAccountsWithProvider:()=>[], accountAttentionReasons:()=>[], isQwenCloudAccount:()=>false,
    setText:(id,value)=>{values[id]=value;}, formatNumber:value=>Number(value||0).toLocaleString('en-US'),
    applyProviderRowArrangement:()=>{},
  });
  new vm.Script(definition('updateOverview')).runInContext(context);
  context.updateOverview();
  assert.equal(values.overviewRequests, '10,000');
  assert.equal(values.overviewErrors, '27');
  assert.equal(values.overviewInputTokens, '1,234,567');
  assert.equal(values.overviewOutputTokens, '3,000');
});
