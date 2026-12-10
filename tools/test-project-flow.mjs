import assert from 'node:assert/strict';
import test from 'node:test';
import { migrationFiles, migrationSql } from './hub-migrations.mjs';

// Replay project-mode planning up to the migration that makes circles mandatory.
const migrations = await migrationFiles(1029);
const { PGlite } = await import('../.tools/node_modules/@electric-sql/pglite/dist/index.js');

await test('project flow derives committed work and stable transitions from existing source events', {
  skip: migrations.some(file => file.endsWith('_project_flow.sql')) ? false : 'project flow uses the baseline'
}, async t => {
  const db = new PGlite();
  t.after(() => db.close());
  await db.exec(`CREATE ROLE app; CREATE ROLE hub; CREATE ROLE hub_web; GRANT ALL ON SCHEMA public TO app;
    DO $$ BEGIN EXECUTE format('GRANT CREATE ON DATABASE %I TO app', current_database()); END $$;
    SET ROLE app;`);
  for (const file of migrations) await db.exec('BEGIN;\n' + (await migrationSql(file)) + '\nCOMMIT;');
  await db.exec(`SELECT public.seed_instance('demo','UTC',20,NULL,ARRAY['docs/superpowers']); SET ROLE hub;`);
  const sql = (query, params) => db.query(query, params).then(result => result.rows);
  const as = (actor, kind) => sql(`SELECT set_config('hub.actor',$1,false),set_config('hub.actor_kind',$2,false)`, [actor, kind]);
  const project = 'sample-project';
  const config = [{ project, stream: 'delivery', stages: [
    { stage: 'queue', statuses: ['open'] },
    { stage: 'active', statuses: ['doing'], entry: true, counts_wip: true, wip_limit: 1 },
    { stage: 'blocked', blocked: true, counts_wip: true },
    { stage: 'delivered', statuses: ['done'], delivery: true }
  ] }];
  const configure = () => sql(`SELECT plan.replace_flow_streams($1::jsonb)`, [JSON.stringify(config)]);
  await as('user:reviewer','human');
  await assert.rejects(configure(), { code: '42501' });
  await as('project-flow','seed');
  await assert.rejects(configure(), { code: '22023', message: /requires its own project readiness policy/ });
  await as('ticket-readiness','seed');
  await sql(`SELECT plan.replace_readiness_policies($1::jsonb)`, [JSON.stringify([{ project }])]);
  await as('project-flow','seed');
  await configure();
  await assert.rejects(sql(`SELECT plan.replace_flow_streams($1::jsonb)`, [JSON.stringify([...config, ...config])]), { code: '22023' });
  await as('user:reviewer','human');
  await sql(`INSERT INTO public.tickets (project,code,summary) VALUES
    ($1,'main-ticket','Main task'), ($1,'side-ticket','Unplanned task'), ('other-project','outside-ticket','Outside the stream'),
    ('other-project','blocker-ticket','An external dependency')`, [project]);
  const flow = async (code, account = 'demo') => (await sql(`SELECT plan.ticket_flow($2,seq) AS flow FROM public.tickets WHERE code=$1`,
    [code, account]))[0].flow;
  const stage = async code => (await flow(code))[0];
  const summary = async (key = project) => (await sql(`SELECT plan.project_flow('demo',$1) AS flow`, [key]))[0].flow;
  const metrics = async () => (await summary())[0];
  const status = (code, value) => sql(`UPDATE public.tickets SET status=$2 WHERE code=$1`, [code, value]);
  const projectEvents = async () => (await sql(`SELECT count(*)::int AS count FROM graph.event e
    JOIN graph.node n ON (n.account,n.id)=(e.account,e.node_id) WHERE n.kind='project' AND n.key=$1`, [project]))[0].count;
  const ticketEvents = async code => (await sql(`SELECT count(*)::int AS count FROM graph.event e JOIN graph.ticket g
    ON (g.account,g.node_id)=(e.account,e.node_id) JOIN public.tickets t ON t.seq=g.ticket_seq
    WHERE e.kind='ticket' AND t.code=$1`, [code]))[0].count;
  const properties = (code, value) => sql(`UPDATE graph.node n SET properties=n.properties || $2::jsonb
    FROM graph.ticket g JOIN public.tickets t ON t.seq=g.ticket_seq
    WHERE (n.account,n.id)=(g.account,g.node_id) AND t.code=$1`, [code, JSON.stringify(value)]);

  assert.equal((await stage('main-ticket')).stage, 'queue');
  assert.equal((await metrics()).wip, 0);
  assert.deepEqual(await summary('other-project'), []);
  assert.deepEqual(await flow('outside-ticket'), []);
  assert.deepEqual(await flow('main-ticket', 'different-account'), []);
  await properties('outside-ticket',{work_category:'legacy-other-label',flow_blocked_reason:'Outside of flow'});
  assert.deepEqual(await flow('outside-ticket'), []);
  await assert.rejects(properties('side-ticket',{work_category:'unsupported'}), { code: 'GPRVL' });
  await properties('side-ticket',{work_category:'unplanned'});
  await assert.rejects(status('main-ticket','doing'), { code: 'P0R01' });
  for (const code of ['main-ticket','side-ticket']) {
    await properties(code,{intent:'Publish the update',definition_of_done:['Verify the update'],dependencies_declared:true});
    await sql(`INSERT INTO plan.ticket_estimate(ticket_seq,effort_sp)
      SELECT seq,2 FROM public.tickets WHERE code=$1`, [code]);
    await sql(`INSERT INTO plan.ticket_wsjf(ticket_seq,business_value,time_criticality,risk_opportunity)
      SELECT seq,5,3,2 FROM public.tickets WHERE code=$1`, [code]);
  }
  await status('main-ticket','doing');
  assert.equal((await metrics()).wip, 1);
  assert.equal((await stage('side-ticket')).stage, 'queue');
  await status('side-ticket','doing');
  assert.equal((await metrics()).stages.find(s => s.stage === 'active').over_wip_limit, true);

  await sql(`INSERT INTO graph.edge (src, src_kind, rel, dst, dst_kind)
    SELECT blocker.node_id,'ticket','blocks',target.node_id,'ticket'
    FROM graph.ticket blocker JOIN public.tickets b ON b.seq=blocker.ticket_seq AND b.code='blocker-ticket',
      graph.ticket target JOIN public.tickets t ON t.seq=target.ticket_seq AND t.code='main-ticket'`);
  assert.equal((await stage('main-ticket')).stage, 'blocked');
  assert.equal((await stage('main-ticket')).blocked_reason, 'Open predecessor');
  assert.equal((await metrics()).stages.find(s => s.stage === 'active').over_wip_limit, false);
  assert.equal((await metrics()).wip, 2);
  const beforeUnblock = await ticketEvents('main-ticket');
  await status('blocker-ticket','done');
  assert.equal((await stage('main-ticket')).stage, 'active');
  assert.equal(await ticketEvents('main-ticket'), beforeUnblock + 1);
  await properties('main-ticket',{flow_blocked_reason:'Waiting for review'});
  assert.equal((await stage('main-ticket')).blocked_reason, 'Waiting for review');
  await properties('main-ticket',{flow_blocked_reason:null});
  await properties('main-ticket',{definition_of_done_evidence:{'Verify the update':'ci://example/update'}});
  await status('main-ticket','done');
  const delivered = await stage('main-ticket');
  assert.deepEqual(delivered.history.map(event => event.stage), ['queue','active','blocked','active','blocked','active','delivered']);
  assert.equal(delivered.history.length, new Set(delivered.history.map(event => event.key)).size);
  assert.equal((await metrics()).wip, 1);
  assert.equal((await metrics()).delivery_count, 1);
  assert.equal((await metrics()).lead_time_samples, 1);

  const eventsAfterDelivery = await projectEvents();
  const ticketEventsAfterDelivery = await ticketEvents('main-ticket');
  await status('main-ticket','done');
  await as('project-flow','seed');
  await configure();
  assert.deepEqual(await stage('main-ticket'), delivered);
  assert.equal(await projectEvents(), eventsAfterDelivery);
  assert.equal(await ticketEvents('main-ticket'), ticketEventsAfterDelivery);
  config[0].stages[1].wip_limit = 2;
  await configure();
  assert.equal(await projectEvents(), eventsAfterDelivery + 1);
  assert.equal(await ticketEvents('main-ticket'), ticketEventsAfterDelivery + 1);
  await as('user:reviewer','human');
  await sql(`UPDATE public.tickets SET project='other-project' WHERE code='main-ticket'`);
  assert.deepEqual(await flow('main-ticket'), []);
  await sql(`UPDATE public.tickets SET project=$1 WHERE code='main-ticket'`, [project]);
  assert.deepEqual((await stage('main-ticket')).history.map(event => event.stage), ['delivered']);
  assert.equal((await stage('main-ticket')).delivery_count, 0);

  await as('jira','service:jira');
  await sql(`INSERT INTO public.tickets(project,code,summary,status,legacy_id,imported_updated_at)
    VALUES ($1,'jira-ticket','Source timestamp','doing','APP-1','2026-01-02T09:00Z')`, [project]);
  await sql(`UPDATE public.tickets SET status='done',imported_updated_at='2026-01-03T09:00Z' WHERE code='jira-ticket'`);
  const jira = await stage('jira-ticket');
  assert.equal(jira.lead_time_seconds, 86400);
  assert.equal(new Date(jira.history[1].source_at).toISOString(), '2026-01-03T09:00:00.000Z');

  await as('ticket-readiness','seed');
  await sql(`SELECT plan.replace_readiness_policies('[]')`);
  assert.deepEqual(await flow('jira-ticket'), []);
  assert.deepEqual(await summary(), []);
});
