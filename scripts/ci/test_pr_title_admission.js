'use strict';

// Run the shipped actions/github-script body with the endpoints it can read.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const {createHash} = require('node:crypto');
const workflows = path.join(__dirname, '../../.github/workflows');
const workflow = fs.readFileSync(path.join(workflows, 'pr-title-admission.yml'), 'utf8');
const code = workflow.split('          script: |\n')[1].split('\n      - name:')[0].replace(/^ {12}/gm, '');
const run = new (Object.getPrototypeOf(async () => {}).constructor)('require', 'context', 'github', 'core', 'process', code);
const policyPath = '.github/workflows/pr-title-check.yml';
const policy = fs.readFileSync(path.join(workflows, 'pr-title-check.yml'));
const b = 'b'.repeat(40), h = 'c'.repeat(40), p = 'd'.repeat(40);
const repo = {id:1244101844, full_name:'EffortlessMetrics/perl-lsp-swarm'};
const ok = data => ({data});

async function exercise(mode, title='ci: update (#42)', extra=[], actor='maintainer', outputs={}, headRef='topic/plan') {
  const shadow = mode.startsWith('phase-');
  const label = {id:22, name:shadow?'phase-'+p:'queue-admission'};
  const pr = {number:17, id:700, node_id:'PR_700', state:'open', draft:false, title, user:{login:'author'},
    base:{repo, sha:b, ref:'main'}, head:{repo, sha:h, ref:headRef}, merge_commit_sha:p, labels:[label,...extra]};
  if (mode === 'fork') pr.head.repo = {id: 29, full_name: 'fork-owner/perl-lsp-swarm'};
  const ref = 'refs/pull/17/merge';
  const context = {repo:{owner:'EffortlessMetrics', repo:'perl-lsp-swarm'},actor,
    eventName:mode==='target'?'pull_request_target':'pull_request',sha:p,ref,
    payload:{sender:{login:actor},action:'labeled',label,number:17,repository:repo,pull_request:structuredClone(pr)}};
  const env = {GITHUB_TRIGGERING_ACTOR:actor,GITHUB_WORKFLOW_REF:repo.full_name+'/.github/workflows/pr-title-admission.yml@'+ref,
    GITHUB_WORKFLOW_SHA:mode==='wrong-workflow'?h:p,GITHUB_RUN_ATTEMPT:mode==='retry'?'2':'1'};
  let prReads=0, contentReads=0;
  const github={rest:{repos:{
    getCollaboratorPermissionLevel:async () => ok({user:{login:actor},permission:'write',role_name:mode==='phase-triage'?'triage':'maintain'}),
    getBranch:async () => ok({name:'main',protected:mode!=='unprotected',commit:{sha:b}}),
    getContent:async ({path,ref}) => {
      if (path === '.github/workflows/pr-title-admission.yml') {
        assert.ok(ref===b||ref===p);
        if (mode === 'absent-definition' && ref === b) throw Error('Protected definition missing');
        const changed = mode === 'phase-source' || mode === 'candidate-definition';
        return ok({type:'file',path,sha:changed && ref===p?h:b});
      }
      assert.equal(path,policyPath); assert.equal(ref,b); contentReads++;
      const bytes=mode==='changed-policy'?Buffer.from(policy.toString().replace("title.matchAll", "title.matchNone")):policy;
      const sha=createHash('sha1').update('blob '+bytes.length+'\0').update(bytes).digest('hex');
      return ok({type:'file',path,size:bytes.length,sha:mode==='wrong-blob'?h:sha,encoding:'base64',content:bytes.toString('base64')});
    }}, pulls:{get:async () => {
      const live = structuredClone(pr);
      if (++prReads===2) {
        if (mode==='changed-title') live.title='other (#44)';
        if (mode==='unlabeled') live.labels=[];
        if (mode==='closed') live.state='closed';
        if (mode==='draft') live.draft=true;
        if (mode==='new-preview') live.merge_commit_sha=h;
        if (mode==='new-head') live.head.sha=p;
        if (mode==='renamed-head') live.head.ref='other/topic';
      }
      return ok(live);
    }}, git:{getRef:async ({ref}) => ok({ref:'refs/'+ref,object:{type:'commit',sha:{
      'heads/main':mode==='new-base'?h:b,'pull/17/head':h,'pull/17/merge':mode==='moved-ref'?h:p}[ref]}}),
    getCommit:async ({commit_sha}) => {
      assert.equal(commit_sha,p);
      return ok({sha:p,parents:[{sha:b},{sha:mode==='wrong-parents'?b:h}]});
    }}}};
  github.rest.issues={listEvents(){}};
  github.paginate={async *iterator() {
    yield ok([{event:'labeled',actor:{login:actor},label}]);
    if (mode === 'phase-title-edit') pr.title = 'title changed during history read';
    if(mode==='phase-withdrawn') yield ok([{event:'unlabeled',actor:{login:actor},label}]);
    if(mode==='phase-late-reapply' && prReads===2) {
      yield ok([{event:'unlabeled',actor:{login:actor},label}, {event:'labeled',actor:{login:actor},label}]);
    }
    if(mode==='phase-repeat') yield ok([{event:'labeled',actor:{login:actor},label}]);
  }};
  const info=[];
  await run(require,context,github,{info:message=>info.push(message),setOutput:(k,v)=>{outputs[k]=v;}},{env});
  assert.equal(prReads,shadow ? 3 : 2);assert.equal(contentReads,1);assert.equal(info.length,1);
}
test('runs the protected title verdict with its existing exemptions',async () => {
  for (const title of ['ci: update (#42)','ci: clarify (#000)','v1.2.3']) await exercise('ok',title);
  await exercise('ok','no issue',[{name:'skip-title-check',id:100}]);
  await exercise('ok','no issue',[],'dependabot[bot]');
  await assert.rejects(exercise('ok','no issue'), /failed protected policy/);
});
test('ordinary admission requires the consumer on both protected base and preview', async () => {
  await assert.rejects(exercise('absent-definition'), /Protected definition missing/);
  await assert.rejects(exercise('candidate-definition'), /source differs from protected main/);
  await exercise('ok', 'ci: retain checked consumer (#42)');
  await assert.rejects(exercise('ok', 'missing issue'), /failed protected policy/);
});
test('rejects stale metadata, changed policy, and the wrong event or preview',async () => {
  for(const mode of ['target','wrong-workflow','retry','unprotected','changed-policy','wrong-blob',
    'changed-title','renamed-head','unlabeled','closed','draft','new-preview','new-head','new-base','moved-ref','wrong-parents','fork']) {
    await assert.rejects(exercise(mode),undefined,mode);
  }
});

test('only a verified subject reaches the independent PR Plan advisory', async () => {
  const badTitle = {};
  await assert.rejects(exercise('ok','no issue',[],'maintainer',badTitle,'deadbee'), /failed protected policy/);
  assert.deepEqual(badTitle, {head_ref:'deadbee'});
  for (const [mode, ref] of [['renamed-head','topic/plan'],['new-head','topic/plan'],['ok','']]) {
    const stale = {};
    await assert.rejects(exercise(mode,'title (#3)',[],'maintainer',stale,ref));
    assert.deepEqual(stale,{});
  }
});

test('actual advisory Bash and summary keep the independent outcome on the same runner', async () => {
  const {spawnSync} = require('node:child_process');
  const {tmpdir} = require('node:os');
  const steps = workflow.split(/^      - name: /m);
  const [, , classify, report] = steps;
  assert.match(classify, /id: head-name\n/);
  assert.match(classify, /HEAD_REF: \$\{\{ steps.title.outputs.head_ref \}\}/);
  assert.match(report, /HEAD_NAME_OUTCOME: \$\{\{ steps.head-name.outcome \}\}/);
  for (const step of [classify,report]) {
    assert.match(step, /continue-on-error: true/);
    assert.match(step, /if: \$\{\{ !cancelled\(\) && steps.title.outputs.head_ref != '' \}\}/);
  }
  const script = step => step.split('        run: |\n')[1].replace(/^ {10}/gm,'');
  const original = fs.readFileSync(path.join(workflows,'pr-plan-head-name-guard.yml'),'utf8');
  const oldShell = script(original);
  const outputDir = fs.mkdtempSync(path.join(tmpdir(),'plan-guard-'));
  try {
    for (const [headRef,status] of [['abc123',0],['abc1234',1],['A'.repeat(40),1],['a'.repeat(41),0],
      ['feature/abc1234',0],['feature/$(false)',0]]) {
      const outputs = {};
      await exercise('ok','title (#42)',[],'maintainer',outputs,headRef);
      const env = {HEAD_REF:outputs.head_ref};
      const checked = spawnSync('bash',['-c',script(classify)],{env,encoding:'utf8'});
      assert.equal(checked.status,status,headRef);
      assert.equal(spawnSync('bash',['-c',oldShell],{env}).status,status);
      if (status===1) assert.match(checked.stdout,/::error::.*Rename/);
      const summary = path.join(outputDir,'summary');
      fs.writeFileSync(summary,'');
      const outcome = status===1 ? 'failure' : 'success';
      const result = spawnSync('bash',['-c',script(report)],{env:{HEAD_NAME_OUTCOME:outcome,GITHUB_STEP_SUMMARY:summary}});
      assert.equal(result.status,0);
      assert.equal(fs.readFileSync(summary,'utf8'),`PR Plan head-name advisory: **${outcome}**\n`);
    }
  } finally { fs.rmSync(outputDir,{recursive:true,force:true}); }
});

test('same title job evaluates the preview-bound shadow without a second runner', async () => {
  await exercise('phase-ok');
  for (const mode of ['phase-triage','phase-repeat','phase-withdrawn','phase-source']) await assert.rejects(exercise(mode));
  const outputs = {};
  await assert.rejects(exercise('phase-late-reapply','title (#42)',[],'maintainer',outputs), /withdrawn/);
  assert.deepEqual(outputs,{});
  await assert.rejects(exercise('phase-ok','title without an issue'), /failed protected policy/);
});

test('refuses a title edited while the phase label history is being read', async () => {
  const outputs = {};
  await assert.rejects(exercise('phase-title-edit', 'title (#42)', [], 'maintainer', outputs),
    /Title, exemptions, or PR subject changed/);
  assert.deepEqual(outputs, {});
});
