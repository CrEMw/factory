<script lang="ts">
  import { onMount, untrack } from 'svelte';
  import { enhance } from '$app/forms';
  import { page } from '$app/state';
  import { dateFormat, t } from '#lib/i18n/index';
  import { authorText } from '#lib/history';
  import { refreshWhileVisible } from '#lib/live';

  let { data, form } = $props();

  type Item = {
    code: string;
    project: string;
    summary: string;
    status: string;
    priority: string | null;
    tags: string[];
    updated_at: string;
    assignee?: string | null;
    components?: string[];
    due_on?: string | null;
    waiting_for?: string | null;
    holder?: string | null;
    held_since?: string | null;
    blockers?: string[];
  };

  const when = dateFormat({ dateStyle: 'medium' });
  // Board columns; cancelled is not on the board, it shows in the list (the "cancelled" filter).
  const BOARD = ['open', 'doing', 'done'] as const;
  const STATUSES = [...BOARD, 'cancelled'] as const;
  const PRIOS = ['p0', 'p1', 'p2', 'p3'] as const;
  const VIEW_NAMES = { board: t('tickets.index.view.board'), prio: t('tickets.index.view.prio'), list: t('tickets.index.view.list'), month: t('tickets.index.view.month') };
  const STATUS_NAMES: Record<string, string> = {
    open: t('tickets.index.status.open'),
    doing: t('tickets.index.status.doing'),
    done: t('tickets.index.status.done'),
    cancelled: t('tickets.index.status.cancelled')
  };

  /** The same URL with params replaced; null removes a param. Changing a filter resets offset. */
  function href(change: Record<string, string | number | null>): string {
    const q = new URLSearchParams(page.url.search);
    if (!('offset' in change)) q.delete('offset');
    q.delete('new');
    for (const [k, v] of Object.entries(change)) {
      if (v === null || v === '') q.delete(k);
      else q.set(k, String(v));
    }
    return q.size ? `?${q}` : '?';
  }

  const circleName = (id: string) => data.saved.circles.find((c) => c.id === id)?.name ?? id;
  const total = $derived(data.projects.reduce((n, p) => n + p.tickets, 0));
  // Counters from hub stats: by status, and by priority among active tickets (open, doing).
  const byStatus = $derived(
    Object.fromEntries(STATUSES.map((s) => [s, data.stats.cells.filter((c) => c.status === s).reduce((n, c) => n + c.tickets, 0)]))
  );
  const byPrio = $derived(
    Object.fromEntries(
      [...PRIOS, null].map((p) => [
        p ?? 'none',
        data.stats.cells.filter((c) => (c.status === 'open' || c.status === 'doing') && c.priority === p).reduce((n, c) => n + c.tickets, 0)
      ])
    )
  );
  const prioGroups = $derived(
    data.list && data.view === 'prio'
      ? [...PRIOS, null].map((p) => ({ prio: p, items: data.list!.items.filter((item) => item.priority === p) }))
      : []
  );

  // Board drag and drop: a card is dropped on a column, a hidden form submits ?/status.
  const QUIET_DAYS = [14, 30, 60];
  const today = new Date().toLocaleDateString('sv'); // YYYY-MM-DD
  const isLate = (item: Item, due: string) => due < today && (item.status === 'open' || item.status === 'doing');
  const attention = $derived<{ name: string; on: boolean; change: Record<string, string | number | null> }[]>([
    { name: t('tickets.index.ready'), on: data.filters.ready, change: { ready: data.filters.ready ? null : 'true' } },
    { name: t('tickets.index.waiting'), on: !!data.filters.waiting, change: { waiting: data.filters.waiting ? null : 'any' } },
    { name: t('tickets.index.overdue'), on: !!data.filters.overdue, change: { overdue: data.filters.overdue ? null : 'true' } },
    ...QUIET_DAYS.map((days) => {
      const on = data.filters.quiet === String(days);
      return { name: t('tickets.index.quiet', { n: days }), on, change: { quiet: on ? null : days } };
    })
  ]);
  // Action names live in the query too, and the filters must stay in it.
  const action = (name: string) => `?/${name}${page.url.search.replace(/^\?/, '&')}`;
  const monthName = dateFormat({ month: 'long', year: 'numeric', timeZone: 'UTC' });
  const weekday = dateFormat({ weekday: 'short', timeZone: 'UTC' });
  const dayMonth = dateFormat({ day: 'numeric', month: 'short', timeZone: 'UTC' });
  const byDay = $derived(Map.groupBy(data.month && data.list ? data.list.items : [], (item) => item.due_on));
  const weekMax = $derived(Math.max(1, ...(data.month?.stats ?? []).flatMap((w) => [w.created, w.done])));
  const exportHref = (format: string) => `/export${href({ format, offset: null })}`;
  let ticked = $state<string[]>([]);
  // A tick lives only while its row is on the page.
  $effect(() => {
    const shown = data.list?.items.map((item) => item.code) ?? [];
    untrack(() => (ticked = ticked.filter((code) => shown.includes(code))));
  });

  let moveForm: HTMLFormElement | undefined = $state();
  let moveCode = $state('');
  let moveStatus = $state('');
  let dragging = $state<string | null>(null);
  let over = $state<string | null>(null);
  let creating = $state(untrack(() => !!form && 'create' in form));
  // The code and not the object: a refresh brings a new object, and a closed form stays closed.
  const draftCode = $derived(data.draft?.code);
  $effect(() => {
    if (draftCode) creating = true;
  });
  onMount(() => refreshWhileVisible(() => dragging !== null || creating || ticked.length > 0));
  function drop(status: string) {
    over = null;
    if (!dragging || !moveForm) return;
    moveCode = dragging;
    moveStatus = status;
    dragging = null;
    queueMicrotask(() => moveForm?.requestSubmit());
  }
</script>

<svelte:head><title>{t('tickets.index.title')} · {data.hubName}</title></svelte:head>

{#snippet marks(item: Item)}
  {#if item.waiting_for}<span class="tag mark">{t('tickets.index.waitsFor', { person: item.waiting_for })}</span>{/if}
  {#each item.blockers ?? [] as b (b)}<a class="tag mark" href="/t/{encodeURIComponent(b)}">{t('tickets.index.blockedBy', { code: b })}</a>{/each}
  {#if item.due_on}<span class="tag" class:mark={isLate(item, item.due_on)}>{t('tickets.index.due', { day: item.due_on })}</span>{/if}
  {#if item.holder && item.held_since}<span>{t('tickets.index.heldBy', { person: authorText(item.holder), since: when.format(new Date(item.held_since)) })}</span>{/if}
{/snippet}

{#snippet card(item: Item)}
  <a class="code" href="/t/{encodeURIComponent(item.code)}"><code>{item.code}</code></a>
  {#if item.priority}<span class="prio {item.priority}">{item.priority}</span>{/if}
  <a class="summary" href="/t/{encodeURIComponent(item.code)}">{item.summary}</a>
  <div class="meta">
    {#if !data.filters.project}<a class="plain" href={href({ project: item.project })}>{item.project}</a>{/if}
    {#if item.assignee}<a class="plain" href={href({ assignee: item.assignee })}>@{item.assignee}</a>{/if}
    {#each item.components ?? [] as c (c)}<a class="plain comp" href={href({ component: c })}>{c}</a>{/each}
    {#each item.tags as tag (tag)}<a class="plain tag" href={href({ tag })}>#{tag}</a>{/each}
    {@render marks(item)}
  </div>
{/snippet}

{#snippet statusSelect(item: Item)}
  <form method="POST" action="?/status" use:enhance class="inline">
    <input type="hidden" name="code" value={item.code} />
    <select name="status" aria-label={t('tickets.index.statusOf', { code: item.code })} onchange={(e) => e.currentTarget.form?.requestSubmit()}>
      {#each STATUSES as s (s)}<option value={s} selected={item.status === s}>{s}</option>{/each}
    </select>
    <noscript><button>ok</button></noscript>
  </form>
{/snippet}

<main>
  <div class="head">
    <h1>{t('tickets.index.title')}</h1>
    <nav class="views" aria-label={t('tickets.index.views')}>
      {#each Object.entries(VIEW_NAMES) as [v, name] (v)}
        <a href={href({ view: v, sort: null })} class:active={data.view === v} aria-current={data.view === v ? 'page' : undefined}>{name}</a>
      {/each}
    </nav>
  </div>

  <div class="bar">
    {#if data.saved.views.length}
      <ul class="saved" aria-label={t('tickets.views.title')}>
        {#each data.saved.views as v (`${v.circle} ${v.name}`)}
          <li>
            <a href="?{v.query}" title={v.circle ? t('tickets.views.sharedWith', { circle: circleName(v.circle) }) : t('tickets.views.own')}>{v.name}</a>
            <form method="POST" action={action('removeView')} use:enhance>
              <input type="hidden" name="name" value={v.name} /><input type="hidden" name="query" value={v.query} /><input type="hidden" name="circle" value={v.circle} />
              <button class="remove" aria-label={t('tickets.views.remove', { name: v.name })}>×</button>
            </form>
          </li>
        {/each}
      </ul>
    {/if}
    <details class="save">
      <summary>{t('tickets.views.save')}</summary>
      <form method="POST" action={action('saveView')} use:enhance>
        <input name="name" required maxlength="60" autocomplete="off" aria-label={t('tickets.views.name')} placeholder={t('tickets.views.name')} />
        <select name="circle" aria-label={t('tickets.views.who')}>
          <option value="">{t('tickets.views.own')}</option>
          {#each data.saved.circles as c (c.id)}<option value={c.id}>{t('tickets.views.sharedWith', { circle: c.name })}</option>{/each}
        </select>
        <button>{t('tickets.common.save')}</button>
      </form>
    </details>
  </div>

  <nav class="chips" aria-label={t('tickets.index.projects')}>
    <a href={href({ project: null })} class:active={!data.filters.project}>{t('tickets.index.allProjects')} <span>{total}</span></a>
    {#each data.projects as p (p.project)}
      <a href={href({ project: p.project })} class:active={data.filters.project === p.project}>{p.project} <span>{p.tickets}</span></a>
    {/each}
  </nav>

  <div class="bar">
    <form method="GET" class="search" role="search">
      {#each ['view', 'project', 'status', 'priority', 'tag', 'assignee', 'component', 'ready', 'waiting', 'holder', 'overdue', 'quiet', 'sort', 'month'] as k (k)}
        {#if page.url.searchParams.get(k)}<input type="hidden" name={k} value={page.url.searchParams.get(k)} />{/if}
      {/each}
      <input type="search" name="q" value={data.filters.q} placeholder={t('tickets.index.searchPlaceholder')} aria-label={t('tickets.index.search')} />
    </form>
    {#if data.view === 'list' || data.view === 'month'}
      <nav class="chips" aria-label={t('tickets.field.status')}>
        {#each [['open,doing', t('tickets.index.filter.active')], ['open', 'open'], ['doing', 'doing'], ['done', 'done'], ['cancelled', t('tickets.index.filter.cancelled')], ['all', t('tickets.common.all')]] as [s, name] (s)}
          <a href={href({ status: s === 'open,doing' ? null : s })} class:active={data.filters.status === s}
            >{name}{#if s in byStatus}&nbsp;<span>{byStatus[s]}</span>{/if}</a
          >
        {/each}
      </nav>
    {/if}
    <nav class="chips" aria-label={t('tickets.field.priority')}>
      <a href={href({ priority: null })} class:active={!data.filters.priority}>{t('tickets.index.any')}</a>
      {#each [...PRIOS, 'none'] as p (p)}
        <a href={href({ priority: p })} class:active={data.filters.priority === p}
          >{p === 'none' ? t('tickets.index.noPrio') : p}&nbsp;<span>{byPrio[p]}</span></a
        >
      {/each}
    </nav>
  </div>

  <div class="bar">
    <nav class="chips" aria-label={t('tickets.index.attention')}>
      {#each attention as a (a.name)}<a href={href(a.change)} class:active={a.on} aria-current={a.on ? 'true' : undefined}>{a.name}</a>{/each}
      {#if data.filters.holder}<a class="active" href={href({ holder: null })}>{t('tickets.index.holder', { person: data.filters.holder })} ×</a>{/if}
    </nav>
    {#if data.list && !data.month}<p class="export small">{t('tickets.index.export')} <a href={exportHref('csv')} download>CSV</a> · <a href={exportHref('md')} download>Markdown</a></p>{/if}
  </div>

  {#if data.people.length || data.components.length || data.filters.assignee || data.filters.component}
    <div class="bar">
      <nav class="chips" aria-label={t('tickets.field.assignee')}>
        <a href={href({ assignee: null })} class:active={!data.filters.assignee}>{t('tickets.index.any')}</a>
        {#each data.people as p (p.handle)}
          <a href={href({ assignee: p.handle })} class:active={data.filters.assignee === p.handle} title={p.name}
            >@{p.handle}&nbsp;<span>{p.active}</span></a
          >
        {/each}
        <a href={href({ assignee: 'none' })} class:active={data.filters.assignee === 'none'}>{t('tickets.index.noAssignee')}</a>
      </nav>
      <form method="GET" class="component">
        {#each ['view', 'project', 'status', 'priority', 'tag', 'assignee', 'q', 'ready', 'waiting', 'holder', 'overdue', 'quiet', 'sort', 'month'] as k (k)}
          {#if page.url.searchParams.get(k)}<input type="hidden" name={k} value={page.url.searchParams.get(k)} />{/if}
        {/each}
        <select name="component" aria-label={t('tickets.field.component')} value={data.filters.component} onchange={(e) => e.currentTarget.form?.requestSubmit()}>
          <option value="">{t('tickets.index.anyComponent')}</option>
          {#each data.components as c (c.slug)}<option value={c.slug}>{c.title} ({c.active})</option>{/each}
          {#if data.filters.component && !data.components.some((c) => c.slug === data.filters.component)}
            <option value={data.filters.component}>{data.filters.component}</option>
          {/if}
        </select>
        <noscript><button>ok</button></noscript>
      </form>
    </div>
  {/if}

  {#if data.filters.tag || data.stats.active_tags.length}
    <nav class="chips tags" aria-label={t('tickets.index.tags')}>
      {#if data.filters.tag}<a class="active" href={href({ tag: null })}>#{data.filters.tag} ×</a>{/if}
      {#each data.stats.active_tags.filter((item) => item.tag !== data.filters.tag) as item (item.tag)}
        <a href={href({ tag: item.tag })}>#{item.tag} <span>{item.tickets}</span></a>
      {/each}
    </nav>
  {/if}

  {#if form?.message}<p role="alert">{form.message}</p>{/if}
  {#if form && 'viewSaved' in form}<p role="status">{t('tickets.common.saved')}</p>{/if}
  {#if form && 'changed' in form}<p role="status">{t('tickets.bulk.changed', { n: form.changed ?? 0 })}</p>{/if}

  {#if data.board}
    <form method="POST" action="?/status" use:enhance bind:this={moveForm} hidden>
      <input name="code" value={moveCode} /><input name="status" value={moveStatus} />
    </form>
    <div class="board">
      {#each BOARD as s (s)}
        {@const col = data.board[s]}
        <section
          class="column card"
          class:over={over === s}
          aria-label={STATUS_NAMES[s]}
          ondragover={(e) => {
            if (dragging) {
              e.preventDefault();
              over = s;
            }
          }}
          ondragleave={() => (over = over === s ? null : over)}
          ondrop={(e) => {
            e.preventDefault();
            drop(s);
          }}
        >
          <h2><span class="pill {s}">{STATUS_NAMES[s]}</span> <span class="muted">{col.total}</span></h2>
          {#each col.items as item (item.code)}
            <article
              class="ticket"
              class:dragging={dragging === item.code}
              draggable="true"
              ondragstart={(e) => {
                dragging = item.code;
                e.dataTransfer?.setData('text/plain', item.code);
              }}
              ondragend={() => (dragging = null)}
            >
              {@render card(item)}
            </article>
          {:else}
            <p class="empty">{t('tickets.index.emptyColumn')}</p>
          {/each}
          {#if col.total > col.items.length}
            <a class="more" href={href({ view: 'list', status: s, sort: s === 'done' ? 'updated' : 'prio' })}
              >{t('tickets.index.more', { n: col.total - col.items.length })}</a
            >
          {/if}
        </section>
      {/each}
    </div>
  {:else if data.view === 'prio' && data.list}
    {#each prioGroups as g (g.prio ?? 'none')}
      {#if g.items.length}
        <section class="group">
          <h2>
            {#if g.prio}<span class="prio {g.prio}">{g.prio}</span>{:else}<span class="muted">{t('tickets.index.noPriority')}</span>{/if}
            <span class="muted">{g.items.length}</span>
          </h2>
          <div class="card rows">
            {#each g.items as item (item.code)}
              <div class="row">
                <div class="grow">{@render card(item)}</div>
                {@render statusSelect(item)}
              </div>
            {/each}
          </div>
        </section>
      {/if}
    {:else}
      <p class="empty">{t('tickets.index.nothing')}</p>
    {/each}
    {#if data.list.total > data.list.items.length}
      <p class="muted">{t('tickets.index.capped', { shown: data.list.items.length, total: data.list.total })}</p>
    {/if}
  {:else if data.month && data.list}
    <div class="month-head">
      <a href={href({ month: data.month.before })} aria-label={t('tickets.month.before')}>←</a>
      <h2>{monthName.format(new Date(data.month.first))}</h2>
      <a href={href({ month: data.month.after })} aria-label={t('tickets.month.after')}>→</a>
      <span class="muted">{t('tickets.month.count', { n: data.list.total })}</span>
    </div>
    <div class="month card">
      {#each data.month.weeks[0] as day (day)}<div class="weekday muted" aria-hidden="true">{weekday.format(new Date(day))}</div>{/each}
      {#each data.month.weeks.flat() as day (day)}
        {@const items = byDay.get(day) ?? []}
        <section class="day" class:other={!day.startsWith(data.month.month)} class:today={day === today} class:none={!items.length} aria-label={dayMonth.format(new Date(day))}>
          <h3><span class="number">{Number(day.slice(8))}</span><span class="full">{weekday.format(new Date(day))}, {dayMonth.format(new Date(day))}</span></h3>
          {#each items as item (item.code)}
            <a class="due" class:late={isLate(item, day)} class:finished={item.status === 'done' || item.status === 'cancelled'} href="/t/{encodeURIComponent(item.code)}"
              ><code>{item.code}</code> {item.summary}</a
            >
          {/each}
        </section>
      {/each}
    </div>
    {#if !data.list.items.length}<p class="empty">{t('tickets.month.nothing')}</p>{/if}
    {#if data.list.total > data.list.items.length}<p class="muted">{t('tickets.index.capped', { shown: data.list.items.length, total: data.list.total })}</p>{/if}
    {#if data.month.stats}
      <section class="card table weeks">
        <h2>{t('tickets.weeks.title')}{#if data.filters.project}<span class="muted">{data.filters.project}</span>{/if}</h2>
        <table>
          <thead><tr><th>{t('tickets.weeks.week')}</th><th>{t('tickets.weeks.created')}</th><th>{t('tickets.weeks.done')}</th></tr></thead>
          <tbody>
            {#each data.month.stats as w (w.week)}
              <tr>
                <td class="nowrap">{dayMonth.format(new Date(w.week))}</td>
                <td><span class="count">{w.created}</span><span class="line" style:width="{(w.created / weekMax) * 70}%"></span></td>
                <td><span class="count">{w.done}</span><span class="line finished" style:width="{(w.done / weekMax) * 70}%"></span></td>
              </tr>
            {/each}
          </tbody>
        </table>
      </section>
    {/if}
  {:else if data.list}
    <div class="card table">
      <table>
        <thead>
          <tr>
            <th
              ><input
                type="checkbox"
                aria-label={t('tickets.bulk.all')}
                checked={ticked.length > 0 && ticked.length === data.list.items.length}
                onchange={(e) => (ticked = e.currentTarget.checked ? data.list!.items.map((item) => item.code) : [])}
              /></th
            >
            <th>{t('tickets.field.code')}</th><th>{t('tickets.field.summary')}</th><th>{t('tickets.field.status')}</th>
            <th><a class="plain" href={href({ sort: data.filters.sort === 'updated' ? null : 'updated' })}>{t('tickets.index.updated')}{data.filters.sort === 'updated' ? ' ↓' : ''}</a></th>
          </tr>
        </thead>
        <tbody>
          {#each data.list.items as item (item.code)}
            <tr>
              <td><input type="checkbox" name="code" form="bulk" value={item.code} bind:group={ticked} aria-label={t('tickets.bulk.tick', { code: item.code })} /></td>
              <td class="nowrap">
                <a class="code" href="/t/{encodeURIComponent(item.code)}"><code>{item.code}</code></a>
                {#if item.priority}<span class="prio {item.priority}">{item.priority}</span>{/if}
              </td>
              <td>
                <a class="summary" href="/t/{encodeURIComponent(item.code)}">{item.summary}</a>
                <div class="meta">
                  {#if !data.filters.project}<a class="plain" href={href({ project: item.project })}>{item.project}</a>{/if}
                  {#if item.assignee}<a class="plain" href={href({ assignee: item.assignee })}>@{item.assignee}</a>{/if}
                  {#each item.components ?? [] as c (c)}<a class="plain comp" href={href({ component: c })}>{c}</a>{/each}
                  {#each item.tags as tag (tag)}<a class="plain tag" href={href({ tag })}>#{tag}</a>{/each}
                  {@render marks(item)}
                </div>
              </td>
              <td>{@render statusSelect(item)}</td>
              <td class="muted nowrap">{when.format(new Date(item.updated_at))}</td>
            </tr>
          {:else}
            <tr><td colspan="5" class="empty">{t('tickets.index.nothing')}</td></tr>
          {/each}
        </tbody>
      </table>
    </div>
    {#if ticked.length}
      <form id="bulk" class="bulk" method="POST" action="?/bulk" use:enhance={() => async ({ result, update }) => {
        if (result.type === 'success') ticked = [];
        else if (result.type === 'failure' && Array.isArray(result.data?.refused)) ticked = result.data.refused;
        await update({ refreshAll: true });
      }}>
        <span class="muted">{t('tickets.bulk.ticked', { n: ticked.length })}</span>
        <select name="status" aria-label={t('tickets.field.status')}>
          <option value="">{t('tickets.field.status')}: —</option>
          {#each STATUSES as s (s)}<option>{s}</option>{/each}
        </select>
        <select name="priority" aria-label={t('tickets.field.priority')}>
          <option value="">{t('tickets.field.priority')}: —</option>
          {#each PRIOS as p (p)}<option>{p}</option>{/each}
          <option value="none">{t('tickets.index.noPriority')}</option>
        </select>
        <select name="project" aria-label={t('tickets.field.project')}>
          <option value="">{t('tickets.field.project')}: —</option>
          {#each data.projects as p (p.project)}<option>{p.project}</option>{/each}
        </select>
        <button>{t('tickets.bulk.apply')}</button>
      </form>
    {/if}
    {#if data.list.total > data.pageSize}
      <nav class="pager" aria-label={t('tickets.index.pages')}>
        {#if data.filters.offset > 0}<a href={href({ offset: Math.max(0, data.filters.offset - data.pageSize) || null })}>{t('tickets.index.prev')}</a>{/if}
        <span class="muted"
          >{t('tickets.index.range', { from: data.filters.offset + 1, to: data.filters.offset + data.list.items.length, total: data.list.total })}</span
        >
        {#if data.filters.offset + data.pageSize < data.list.total}<a href={href({ offset: data.filters.offset + data.pageSize })}>{t('tickets.index.next')}</a>{/if}
      </nav>
    {/if}
  {/if}

  <details id="new" class="card new" bind:open={creating}>
    <summary>{t('tickets.index.new')}</summary>
    {#if data.templates.length}
      <p class="templates">
        {t('tickets.index.template')}
        {#each data.templates as item (item.code)}<a href="{href({ new: item.code })}#new" aria-current={data.draft?.code === item.code ? 'true' : undefined}>{item.summary}</a>{/each}
      </p>
    {/if}
    {#key data.draft?.code}
    <form method="POST" action="?/create" use:enhance class="create">
      <label
        >{t('tickets.field.project')} <input
          name="project"
          required
          autocomplete="off"
          list="projects"
          pattern="[a-z0-9][a-z0-9\-]{'{'}0,39{'}'}"
          title={t('tickets.index.projectPattern')}
          value={data.draft?.project ?? data.filters.project}
        /></label
      >
      <datalist id="projects">
        {#each data.projects as p (p.project)}<option value={p.project}></option>{/each}
      </datalist>
      <label
        >{t('tickets.field.priority')} <select name="priority">
          <option value="">—</option>
          {#each PRIOS as p (p)}<option selected={p === (data.draft ? data.draft.priority : 'p2')}>{p}</option>{/each}
        </select></label
      >
      <label class="wide">{t('tickets.field.summary')} <input name="summary" required autocomplete="off" value={data.draft?.summary ?? ''} /></label>
      <label class="wide">{t('tickets.index.body')} <textarea name="body" rows="4" value={data.draft?.body ?? ''}></textarea></label>
      <label class="wide">{t('tickets.index.tagsField')} <input name="tags" autocomplete="off" value={data.draft?.tags.join(', ') ?? ''} /></label>
      <button>{t('tickets.common.add')}</button>
    </form>
    {/key}
  </details>
</main>

<style>
  main {
    max-width: 1400px;
  }
  .head {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 12px 24px;
    margin: 12px 0 16px;
  }
  .views {
    display: flex;
    padding: 3px;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--card);
  }
  .views a {
    padding: 4px 14px;
    border-radius: 7px;
    color: var(--text);
    text-decoration: none;
    font-size: 14px;
  }
  .views a.active {
    background: var(--accent);
    color: var(--accent-text);
  }
  .bar {
    display: flex;
    flex-wrap: wrap;
    align-items: start;
    gap: 0 16px;
  }
  .search {
    flex: 1 1 280px;
    margin-bottom: 12px;
  }
  .tags a {
    font-size: 12px;
  }
  .export {
    margin: 4px 0 12px auto;
    color: var(--muted);
  }
  .bulk {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
    position: sticky;
    bottom: 0;
    padding: 12px 0;
    background: var(--bg);
  }
  .bulk select {
    width: auto;
    max-width: 100%;
  }
  .mark {
    color: var(--text);
    border-color: var(--accent);
  }
  .saved {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin: 0 0 12px;
    padding: 0;
    list-style: none;
  }
  .saved li {
    display: flex;
    align-items: center;
    padding-left: 10px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: var(--card);
    font-size: 14px;
  }
  .saved a {
    color: var(--text);
    text-decoration: none;
  }
  .remove {
    padding: 4px 10px;
    border: 0;
    background: none;
    color: var(--muted);
  }
  .save {
    margin: 4px 0 12px;
    font-size: 14px;
  }
  .save summary {
    color: var(--muted);
    cursor: pointer;
  }
  .save form {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-top: 8px;
  }
  .save input,
  .save select {
    width: auto;
    max-width: 100%;
  }
  .month-head {
    display: flex;
    align-items: center;
    gap: 12px;
    margin-bottom: 8px;
  }
  .month-head h2 {
    margin: 0;
    font-size: 18px;
  }
  .month-head a {
    padding: 4px 12px;
    text-decoration: none;
  }
  .month {
    display: grid;
    grid-template-columns: repeat(7, minmax(0, 1fr));
    overflow: hidden;
  }
  .weekday,
  .day {
    padding: 6px 8px;
    font-size: 13px;
  }
  .day {
    min-height: 96px;
    border-top: 1px solid var(--line);
  }
  .day:not(:nth-child(7n + 1)) {
    border-left: 1px solid var(--line);
  }
  .day h3 {
    margin: 0 0 4px;
    font-size: 13px;
    font-weight: 400;
  }
  .day .full {
    display: none;
  }
  .day.other h3 {
    color: var(--muted);
    opacity: 0.5;
  }
  .day.today .number {
    padding: 1px 7px;
    border-radius: 10px;
    background: var(--accent);
    color: var(--accent-text);
  }
  .due {
    display: -webkit-box;
    overflow: hidden;
    margin-bottom: 6px;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    color: var(--text);
    text-decoration: none;
  }
  .due:hover {
    color: var(--accent);
  }
  .due.late {
    font-weight: 600;
  }
  .due.finished {
    color: var(--muted);
    text-decoration: line-through;
  }
  .weeks {
    margin-top: 20px;
  }
  .weeks h2 {
    padding: 12px 12px 0;
  }
  .weeks td:not(:first-child) {
    width: 45%;
  }
  .count {
    display: inline-block;
    min-width: 2.5em;
    font-variant-numeric: tabular-nums;
  }
  .line {
    display: inline-block;
    height: 8px;
    border-radius: 2px;
    background: var(--muted);
  }
  .line.finished {
    background: var(--accent);
  }
  .templates {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 12px;
    margin: 0;
    padding: 0 16px 12px;
    font-size: 14px;
  }
  .component {
    margin-bottom: 12px;
  }
  .component select {
    width: auto;
    max-width: 100%;
  }
  .meta .comp {
    border: 1px solid var(--line);
    border-radius: 6px;
    padding: 0 4px;
  }
  h2 {
    display: flex;
    align-items: center;
    gap: 8px;
    margin: 0 0 8px;
    font-size: 14px;
  }
  .board {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 12px;
    align-items: start;
  }
  .column {
    padding: 12px;
    min-height: 120px;
    transition: border-color 0.1s;
  }
  .column.over {
    border-color: var(--accent);
    outline: 2px dashed var(--accent);
  }
  .ticket {
    padding: 8px 10px;
    margin-bottom: 8px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: var(--bg);
    cursor: grab;
  }
  .ticket.dragging {
    opacity: 0.4;
  }
  .ticket .summary {
    display: block;
    margin-top: 2px;
  }
  .more {
    display: block;
    font-size: 13px;
    text-decoration: none;
  }
  .group {
    margin-bottom: 20px;
  }
  .rows .row {
    display: flex;
    align-items: start;
    gap: 12px;
    padding: 8px 12px;
    border-bottom: 1px solid var(--line);
  }
  .rows .row:last-child {
    border-bottom: 0;
  }
  .grow {
    flex: 1;
    min-width: 0;
  }
  .meta {
    display: flex;
    flex-wrap: wrap;
    gap: 2px 8px;
    color: var(--muted);
    font-size: 12px;
  }
  .inline select {
    width: auto;
    padding: 2px 6px;
    font-size: 13px;
  }
  .table {
    overflow-x: auto;
  }
  .code,
  .summary,
  .plain {
    color: var(--text);
    text-decoration: none;
  }
  .meta .plain {
    color: var(--muted);
  }
  .summary {
    font-weight: 550;
  }
  .code:hover,
  .summary:hover,
  .plain:hover {
    color: var(--accent);
  }
  .empty {
    padding: 24px 8px;
    text-align: center;
    color: var(--muted);
  }
  .pager {
    display: flex;
    gap: 16px;
    justify-content: center;
    margin: 12px 0;
  }
  .new {
    margin: 24px 0 0;
  }
  .new summary {
    padding: 12px 16px;
    cursor: pointer;
    font-weight: 600;
  }
  .create {
    display: grid;
    grid-template-columns: 200px 140px 1fr;
    gap: 12px 16px;
    align-items: end;
    padding: 0 16px 16px;
  }
  .wide {
    grid-column: 1 / -1;
  }
  .create button {
    justify-self: start;
  }
  @media (max-width: 900px) {
    .board {
      grid-template-columns: 1fr;
    }
  }
  @media (max-width: 640px) {
    .month {
      display: block;
    }
    .weekday,
    .day.none,
    .day .number {
      display: none;
    }
    .day {
      min-height: 0;
      border-left: 0;
    }
    .day .full {
      display: inline;
    }
    .create {
      grid-template-columns: 1fr;
    }
  }
</style>
