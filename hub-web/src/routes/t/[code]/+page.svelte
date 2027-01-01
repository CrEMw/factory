<script lang="ts">
  import { enhance } from '$app/forms';
  import { documentHref } from '#lib/document-url';
  import { FIB } from '#lib/plan/forms';
  import { wsjfText } from '#lib/plan/flags';
  import { dateFormat, t } from '#lib/i18n/index';
  import { authorText, changeText, groupHistory } from '#lib/history';
  import Discussion from './Discussion.svelte';
  import TextEditor from './TextEditor.svelte';

  let { data, form } = $props();

  const when = dateFormat({ dateStyle: 'medium', timeStyle: 'short' });
  const ticket = $derived(data.ticket);

  // Graph links: "Waits for" are this ticket's blockers, "Unblocks" what it blocks,
  // "Part of" the parent and "Subtasks" by part_of, "Related" relates_to and duplicates.
  type Link = NonNullable<typeof data.links>['links'][number];
  const links = $derived(data.links?.links ?? []);
  const pick = (rel: string, dir: 'in' | 'out') => links.filter((l: Link) => l.rel === rel && l.dir === dir);
  const groups = $derived([
    { title: t('tickets.links.group.waits'), items: pick('blocks', 'in') },
    { title: t('tickets.links.group.unblocks'), items: pick('blocks', 'out') },
    { title: t('tickets.links.group.partOf'), items: pick('part_of', 'out') },
    { title: t('tickets.links.group.subtasks'), items: pick('part_of', 'in') },
    { title: t('tickets.links.group.related'), items: [...pick('relates_to', 'out'), ...pick('relates_to', 'in'), ...pick('duplicates', 'out'), ...pick('duplicates', 'in')] }
  ]);
  // Current estimate and WSJF prefill the forms.
  const est = $derived(data.planFields?.estimate ?? null);
  const wsjfCur = $derived(data.planFields?.wsjf ?? null);
  type WsjfKey = 'business_value' | 'time_criticality' | 'risk_opportunity';
  const history = $derived(groupHistory(data.history ?? []));
  const stated = (c: NonNullable<NonNullable<(typeof history)[number]['meta']>['claim']>) =>
    [c.model, c.effort, c.ultracode ? 'ultracode' : undefined, c.session].filter(Boolean).join(' · ');
  const keep = () => ({ update }: { update: (o?: { reset?: boolean }) => Promise<void> }) => update({ reset: false });
  const REPEATS = [
    ['P1D', t('tickets.repeat.day')],
    ['P1W', t('tickets.repeat.week')],
    ['P2W', t('tickets.repeat.twoWeeks')],
    ['P1M', t('tickets.repeat.month')],
    ['P3M', t('tickets.repeat.quarter')],
    ['P1Y', t('tickets.repeat.year')]
  ];
</script>

<svelte:head><title>{ticket.code}: {ticket.summary} · {data.hubName}</title></svelte:head>

<main>
  <p class="crumbs">
    <a href="/?project={encodeURIComponent(ticket.project)}">{ticket.project}</a> / <code>{ticket.code}</code>
    · <a href="/?new={encodeURIComponent(ticket.code)}#new">{t('tickets.ticket.again')}</a>
    · <a href="/meetings?ticket={encodeURIComponent(ticket.code)}">{t('meetings.ticketNavigation')}</a>
  </p>
  <h1>{ticket.summary}</h1>
  <p class="meta">
    <span class="pill {ticket.status}">{ticket.status}</span>
    {#if ticket.priority}<span class="prio {ticket.priority}">{ticket.priority}</span>{/if}
    <span class="muted">{t('tickets.ticket.meta', { seq: ticket.seq, created: when.format(new Date(ticket.created_at)), updated: when.format(new Date(ticket.updated_at)) })}</span>
  </p>
  {#if ticket.tags.length}<p class="tag">{ticket.tags.join(' · ')}</p>{/if}
  {#if ticket.waiting_for || ticket.due_on || ticket.repeat_every || ticket.holder}
    <p class="meta small">
      {#if ticket.waiting_for}<a class="tag" href="/?waiting={encodeURIComponent(ticket.waiting_for)}&view=list">{t('tickets.index.waitsFor', { person: ticket.waiting_for })}</a>{/if}
      {#if ticket.due_on}<span class="tag">{t('tickets.index.due', { day: ticket.due_on })}</span>{/if}
      {#if ticket.repeat_every}<span class="tag">{t('tickets.ticket.repeats', { every: REPEATS.find(([every]) => every === ticket.repeat_every)?.[1] ?? ticket.repeat_every })}</span>{/if}
      {#if ticket.holder}
        <span>{t('tickets.index.heldBy', { person: authorText(ticket.holder.holder), since: when.format(new Date(ticket.holder.since)) })}</span>
        {#if ticket.holder.session}<span>{t('tickets.ticket.session')} <code>{ticket.holder.session}</code></span>{/if}
      {/if}
    </p>
  {/if}
  {#if ticket.assignee || ticket.components?.length}
    <p class="meta small">
      {#if ticket.assignee}<a href="/?assignee={encodeURIComponent(ticket.assignee)}&view=list">@{ticket.assignee}</a>{/if}
      {#each ticket.components ?? [] as c (c)}<a class="tag" href="/?component={encodeURIComponent(c)}&view=list">{c}</a>{/each}
    </p>
  {/if}

  <div class="layout">
    <div class="main">
      <article class="card prose">
        {#if ticket.body}{@html data.html}{:else}<p class="muted">{t('tickets.ticket.noBody')}</p>{/if}
      </article>

      <!-- The page component stays on the way to another ticket; the draft must not. -->
      {#key ticket.code}<TextEditor {ticket} version={data.textVersion} {form} />{/key}

      {#key ticket.code}<Discussion discussion={data.discussion} failed={data.discussionFailed} signedIn={data.signedIn} {form} />{/key}

      <section class="card history">
        <h2>{t('tickets.history.title')}</h2>
        {#if data.historyFailed}
          <p class="muted small" role="alert">{t('tickets.history.failed')}</p>
        {:else if data.history === null}
          <p class="muted small">{t('tickets.history.missing')}</p>
        {:else}
          <ol>
            {#each history as e, i (i)}
              <li>
                <p class="meta small">
                  <time datetime={e.at}>{when.format(new Date(e.at))}</time>
                  <span>{e.meta?.owner ? `@${e.meta.owner}` : e.actor}</span>
                  {#if e.actor_kind === 'human' || e.actor_kind === 'agent'}<span class="tag">{t(e.actor_kind === 'human' ? 'tickets.history.human' : 'tickets.history.agent')}</span>{:else}<span class="tag">{e.actor_kind}</span>{/if}
                  {#if e.meta?.owner_unbound}<span class="tag">{t('tickets.history.unbound')}</span>{/if}
                  {#if e.meta?.client}<code title={t('tickets.history.client', { client: e.meta.client })}>{e.meta.client.slice(0, 8)}</code>{/if}
                </p>
                <ul class="small">
                  {#each e.rows as r, j (j)}<li>{changeText(r)}{#if r.version}{' · '}<a href="/t/{encodeURIComponent(ticket.code)}/history/{r.version}">{t('tickets.history.compare')}</a>{/if}</li>{/each}
                </ul>
                {#if e.meta?.claim?.why}<p class="small">{e.meta.claim.why}</p>{/if}
                {#if e.meta?.claim && stated(e.meta.claim)}<p class="muted small">{t('tickets.history.stated')}: {stated(e.meta.claim)}</p>{/if}
              </li>
            {:else}
              <li class="muted small">{t('tickets.history.none')}</li>
            {/each}
          </ol>
        {/if}
      </section>
    </div>

    <aside>
      <form class="card ticket-update" method="POST" action="?/update" use:enhance={() => ({ update }) => update({ reset: false })}>
        <label
          >{t('tickets.field.status')} <select name="status" value={ticket.status}>
            <option>open</option><option value="doing">doing</option><option>done</option><option>cancelled</option>
          </select></label
        >
        <label class="starting-duration" title={t('tickets.estimate.remainingHint')}>
          {t('tickets.estimate.remaining')} <input name="remaining_hd" type="number" min="1" max="1000" step="1" inputmode="numeric" />
        </label>
        <label
          >{t('tickets.field.priority')} <select name="priority" value={ticket.priority ?? ''}>
            <option value="">—</option><option>p0</option><option>p1</option><option>p2</option><option>p3</option>
          </select></label
        >
        <label
          >{t('tickets.field.project')} <input
            name="project"
            required
            list="projects"
            pattern="[a-z0-9][a-z0-9\-]{'{'}0,39{'}'}"
            value={ticket.project}
          /></label
        >
        <input type="hidden" name="due_on_was" value={ticket.due_on ?? ''} />
        <input type="hidden" name="waiting_for_was" value={ticket.waiting_for ?? ''} />
        <input type="hidden" name="repeat_every_was" value={ticket.repeat_every ?? ''} />
        <label>{t('tickets.field.due')} <input name="due_on" type="date" min="2000-01-01" max="2100-12-31" value={ticket.due_on ?? ''} /></label>
        <label title={t('tickets.ticket.repeatHint')}
          >{t('tickets.field.repeat')} <select name="repeat_every" value={ticket.repeat_every ?? ''}>
            <option value="">—</option>
            {#each REPEATS as [every, name] (every)}<option value={every}>{name}</option>{/each}
            {#if ticket.repeat_every && !REPEATS.some(([every]) => every === ticket.repeat_every)}<option>{ticket.repeat_every}</option>{/if}
          </select></label
        >
        {#if data.fields}
          <label title={t('tickets.ticket.waitingHint')}
            >{t('tickets.field.waiting')} <select name="waiting_for" value={ticket.waiting_for ?? ''}>
              <option value="">—</option>
              {#each data.fields.people as p (p.handle)}<option value={p.handle}>{p.name} ({p.handle})</option>{/each}
            </select></label
          >
        {/if}
        <datalist id="projects">
          {#each data.projects as p (p.project)}<option value={p.project}></option>{/each}
        </datalist>
        <button>{t('tickets.common.save')}</button>
        {#if form?.message}<p role="alert">{form.message}</p>{:else if form?.saved}<p class="muted" role="status">{t('tickets.common.saved')}</p>{/if}
      </form>

      <section class="card fields">
        <h2>{t('tickets.fields.title')}</h2>
        {#if data.fieldsFailed}
          <p class="muted small" role="alert">{t('tickets.fields.failed')}</p>
        {:else if data.fields === null}
          <p class="muted small">{t('tickets.fields.missing')}</p>
        {:else}
          <form method="POST" action="?/fields" use:enhance={keep}>
            <label
              >{t('tickets.field.assignee')} <select name="assignee" value={ticket.assignee ?? ''}>
                <option value="">—</option>
                {#each data.fields.people as p (p.handle)}<option value={p.handle}>{p.name} ({p.handle})</option>{/each}
              </select></label
            >
            <fieldset>
              <legend>{t('tickets.fields.components')}</legend>
              <div class="checks">
                {#each data.fields.components as c (c.slug)}
                  <label class="check" title={c.description ?? c.title}
                    ><input type="checkbox" name="component" value={c.slug} checked={ticket.components?.includes(c.slug)} />
                    {c.title}{#if c.project}<span class="muted"> · {c.project}</span>{/if}</label
                  >
                {:else}
                  <p class="muted small">{t('tickets.components.none')}</p>
                {/each}
              </div>
            </fieldset>
            <button>{t('tickets.common.save')}</button>
            {#if form?.fieldsMessage}<p role="alert">{form.fieldsMessage}</p>{:else if form?.fieldsSaved}<p class="muted" role="status">{t('tickets.common.saved')}</p>{/if}
          </form>
        {/if}
      </section>

      {#if data.own.length}
        <section class="card fields">
          <h2>{t('tickets.own.title')}</h2>
          <form method="POST" action="?/own" use:enhance={keep}>
            {#each data.own as f (f.name)}
              {@const text = f.values.join('\n')}
              <input type="hidden" name="{f.name}_was" value={JSON.stringify(f.values)} />
              <label
                >{f.name.replace(/^[^_]+_/, '').replaceAll('_', ' ')}
                {#if !f.one || f.type === 'string'}
                  <textarea name={f.name} rows={Math.min(6, text.split('\n').length + (f.one ? 0 : 1))} value={text} readonly={!f.one && f.values.some((v) => String(v).includes('\n'))} title={f.one ? undefined : t('tickets.own.lines')}></textarea>
                {:else if f.type === 'boolean'}
                  <select name={f.name} value={text}><option value="">—</option><option value="true">{t('tickets.own.yes')}</option><option value="false">{t('tickets.own.no')}</option></select>
                {:else}
                  <input name={f.name} type={f.type} step="any" value={text} />
                {/if}
              </label>
            {/each}
            <button>{t('tickets.common.save')}</button>
            {#if form?.ownMessage}<p role="alert">{form.ownMessage}</p>{:else if form?.ownSaved}<p class="muted" role="status">{t('tickets.common.saved')}</p>{/if}
          </form>
        </section>
      {/if}

      <section class="card plan">
        <h2>{t('tickets.estimate.title')}</h2>
        <form method="POST" action="?/estimate" use:enhance={keep}>
          <label
            >{t('tickets.estimate.points')} <select name="effort_sp" required>
              <option value="">—</option>
              {#each FIB as f (f)}<option value={f} selected={est?.effort_sp === f}>{f}</option>{/each}
            </select></label
          >
          <div class="pair">
            <label title={t('tickets.estimate.aggressiveHint')}>{t('tickets.estimate.aggressive')} <input name="aggressive_hd" value={est?.aggressive_hd ?? ''} type="number" min="1" max="1000" step="1" inputmode="numeric" /></label>
            <label title={t('tickets.estimate.safeHint')}>{t('tickets.estimate.safe')} <input name="safe_hd" value={est?.safe_hd ?? ''} type="number" min="1" max="2000" step="1" inputmode="numeric" /></label>
          </div>
          <div class="pair">
            <label title={t('tickets.estimate.remainingHint')}>{t('tickets.estimate.remaining')} <input name="remaining_hd" value={est?.remaining_hd ?? ''} type="number" min="0" max="1000" step="1" inputmode="numeric" /></label>
            <label>{t('tickets.estimate.notBefore')} <input name="start_not_before" value={est?.start_not_before ?? ''} type="date" min="2000-01-01" max="2100-12-31" /></label>
          </div>
          <p class="muted small">{t('tickets.estimate.wholeVersion')}</p>
          <button>{t('tickets.estimate.submit')}</button>
          {#if form?.estimateMessage}<p role="alert">{form.estimateMessage}</p>{:else if form?.estimateSaved}<p class="muted" role="status">{t('tickets.estimate.saved')}</p>{/if}
        </form>
        <h2>WSJF</h2>
        <form method="POST" action="?/wsjf" use:enhance={keep}>
          {#each [['business_value', t('tickets.wsjf.businessValue')], ['time_criticality', t('tickets.wsjf.timeCriticality')], ['risk_opportunity', t('tickets.wsjf.riskOpportunity')]] as [name, title] (name)}
            <label
              >{title} <select {name} required>
                <option value="">—</option>
                {#each FIB as f (f)}<option value={f} selected={wsjfCur?.[name as WsjfKey] === f}>{f}</option>{/each}
              </select></label
            >
          {/each}
          <p class="muted small">{t('tickets.wsjf.hint')}</p>
          <button>{t('tickets.wsjf.save')}</button>
          {#if form?.wsjfMessage}<p role="alert">{form.wsjfMessage}</p>{:else if form?.wsjfSaved}<p class="muted" role="status">{t('tickets.wsjf.saved', { value: wsjfText(form.wsjfValue) })}</p>{/if}
        </form>
        {#if !data.signedIn}<p class="muted small">{t('tickets.wsjf.needSession')}</p>{/if}
      </section>

      <section class="card links">
        <h2>{t('tickets.links.title')}</h2>
        {#if data.linksFailed}
          <p class="muted small" role="alert">{t('tickets.links.failed')}</p>
        {:else if data.links === null}
          <p class="muted small">{t('tickets.links.missing')}</p>
        {:else}
          {#each groups as g (g.title)}
            {#if g.items.length}
              <h3>{g.title}</h3>
              <ul>
                {#each g.items as l (l.id)}
                  <li>
                    {#if l.kind === 'ticket'}
                      <a href="/t/{encodeURIComponent(l.key)}"><code>{l.key}</code> {l.summary}</a>
                      {#if l.status}<span class="pill {l.status}">{l.status}</span>{/if}
                    {:else}
                      <span><span class="tag">{l.kind}</span> {l.key}</span>
                    {/if}
                    {#if l.rel === 'duplicates'}<span class="tag">{l.dir === 'out' ? t('tickets.links.duplicate') : t('tickets.links.hasDuplicate')}</span>{/if}
                    {#if l.state === 'proposed'}<span class="tag">{t('tickets.links.proposed')}</span>{/if}
                    <span class="actions">
                      {#if l.state === 'proposed'}
                        <form method="POST" action="?/confirm" use:enhance={keep}>
                          <input type="hidden" name="id" value={l.id} /><button class="small">{t('tickets.links.confirm')}</button>
                        </form>
                      {/if}
                      <form method="POST" action="?/close" use:enhance={keep}>
                        <input type="hidden" name="id" value={l.id} />
                        <input type="hidden" name="reason" value={l.state === 'proposed' ? 'rejected' : 'removed'} />
                        <button class="small">{l.state === 'proposed' ? t('tickets.links.reject') : t('tickets.links.remove')}</button>
                      </form>
                    </span>
                  </li>
                {/each}
              </ul>
            {/if}
          {/each}
          {#if !links.length}<p class="muted small">{t('tickets.links.none')}</p>{/if}
          <form class="link" method="POST" action="?/link" use:enhance={keep}>
            <select name="kind" aria-label={t('tickets.links.kind')}>
              <option value="blocks:in">{t('tickets.links.kind.waits')}</option>
              <option value="blocks:out">{t('tickets.links.kind.blocks')}</option>
              <option value="part_of:out">{t('tickets.links.kind.partOf')}</option>
              <option value="part_of:in">{t('tickets.links.kind.subtask')}</option>
              <option value="relates_to:out">{t('tickets.links.kind.relates')}</option>
              <option value="duplicates:out">{t('tickets.links.duplicate')}</option>
            </select>
            <input name="other" required placeholder={t('tickets.links.codePlaceholder')} pattern="[0-9A-Za-z]{'{'}1,20{'}'}" aria-label={t('tickets.links.code')} />
            <button>{t('tickets.links.submit')}</button>
          </form>
          {#if !data.signedIn}<p class="muted small">{t('tickets.links.needSession')}</p>{/if}
          {#if form?.linkMessage}<p role="alert">{form.linkMessage}</p>{/if}
        {/if}
      </section>

      {#if ticket.documents.length}
        <section class="card docs">
          <h2>{t('tickets.ticket.documents')}</h2>
          <ul>
            {#each ticket.documents as d (d.repo + d.path + d.rel)}
              <li>
                <span class="tag">{d.role}</span>
                <a href={documentHref(d.repo, d.path)}>{d.title}</a>
                <!-- rel from git: a `Ticket:` line describes the ticket, a `Closes:` line closes it. -->
                <span class="tag">{d.rel === 'closes' ? t('tickets.ticket.docCloses') : t('tickets.ticket.docDescribes')}</span>
              </li>
            {/each}
          </ul>
        </section>
      {/if}
      {#if ticket.transcript_ref}<p class="muted small">{t('tickets.ticket.call')} <code>{ticket.transcript_ref}</code></p>{/if}
    </aside>
  </div>
</main>

<style>
  .crumbs {
    margin: 12px 0 4px;
    color: var(--muted);
  }
  .meta {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
    margin: 8px 0 4px;
  }
  .layout {
    display: grid;
    grid-template-columns: minmax(0, 1fr) 280px;
    gap: 16px;
    align-items: start;
    margin-top: 16px;
  }
  article {
    padding: 20px 24px;
  }
  .main {
    display: grid;
    gap: 16px;
    min-width: 0;
  }
  .history {
    padding: 12px 16px;
  }
  .history h2 {
    margin: 0 0 8px;
    font-size: 15px;
  }
  .history ol {
    margin: 0;
    padding: 0;
    list-style: none;
    display: grid;
    gap: 10px;
  }
  .history ul {
    margin: 0;
    padding-left: 18px;
  }
  .history p {
    margin: 2px 0;
    overflow-wrap: anywhere;
  }
  aside {
    display: grid;
    gap: 16px;
  }
  form {
    display: grid;
    gap: 12px;
    padding: 16px;
  }
  .docs {
    padding: 12px 16px;
  }
  .docs h2 {
    margin: 0 0 8px;
    font-size: 15px;
  }
  .docs ul {
    margin: 0;
    padding: 0;
    list-style: none;
    display: grid;
    gap: 8px;
  }
  .docs li {
    display: grid;
  }
  .small {
    font-size: 13px;
    overflow-wrap: anywhere;
  }
  .links {
    padding: 12px 16px;
    display: grid;
    gap: 6px;
  }
  .plan {
    padding: 12px 16px;
    display: grid;
    gap: 6px;
  }
  .plan h2 {
    margin: 0;
    font-size: 15px;
  }
  .plan form {
    padding: 0 0 8px;
    gap: 8px;
  }
  .plan .pair {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 8px;
  }
  .plan p {
    margin: 0;
  }
  .fields {
    padding: 12px 16px;
    display: grid;
    gap: 6px;
  }
  .fields h2 {
    margin: 0;
    font-size: 15px;
  }
  .fields form {
    padding: 0;
  }
  fieldset {
    margin: 0;
    padding: 0;
    border: 0;
    min-width: 0;
  }
  legend {
    padding: 0;
    margin-bottom: 4px;
  }
  .checks {
    display: grid;
    gap: 2px;
    max-height: 240px;
    overflow-y: auto;
    font-size: 13px;
  }
  .check {
    display: flex;
    gap: 6px;
    align-items: baseline;
    overflow-wrap: anywhere;
  }
  .check input {
    flex: none;
    width: auto;
  }
  .links h2 {
    margin: 0;
    font-size: 15px;
  }
  .links h3 {
    margin: 6px 0 0;
    font-size: 13px;
    color: var(--muted);
  }
  .links ul {
    margin: 0;
    padding: 0;
    list-style: none;
    display: grid;
    gap: 6px;
  }
  .links li {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px;
    overflow-wrap: anywhere;
  }
  .actions {
    display: inline-flex;
    gap: 4px;
    margin-left: auto;
  }
  .actions form {
    display: inline;
    padding: 0;
  }
  .ticket-update:not(:has(select[name='status'] option[value='doing']:checked)) .starting-duration {
    display: none;
  }
  form.link {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    padding: 0;
  }
  form.link input {
    width: 7em;
  }
  @media (max-width: 800px) {
    .layout {
      grid-template-columns: 1fr;
    }
  }
</style>
