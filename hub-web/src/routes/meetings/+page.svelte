<script lang="ts">
  import { dateFormat, t } from '#lib/i18n/index';

  let { data } = $props();
  const when = dateFormat({ dateStyle: 'medium', timeStyle: 'short' });
  const seriesGroups = $derived(Object.entries(Object.groupBy(data.result.items, (row) => row.series)));
  const standaloneSeries = $derived(data.seriesNodes.filter((series) => !seriesGroups.some(([key]) => key === series.key)));

  function href(series?: string, offset?: number) {
    const search = new URLSearchParams();
    if (series) search.set('series', series);
    if (data.ticket) search.set('ticket', data.ticket);
    if (offset) search.set('offset', String(offset));
    return search.size ? `/meetings?${search}` : '/meetings';
  }
</script>

<svelte:head><title>{t('meetings.title')} · {data.hubName}</title></svelte:head>

<main>
  {#if data.series || data.ticket}
    <p><a href="/meetings">{t('meetings.title')}</a></p>
  {/if}
  <h1>{data.ticket ? t('meetings.forTicket', { ticket: data.ticket }) : t('meetings.title')}</h1>
  {#each seriesGroups as [series, occurrences] (series)}
    {#if occurrences?.length}
      <section class="card series">
        <h2>
          {#if data.series}
            {occurrences[0].series_title}
          {:else}
            <a href={href(series)}>{occurrences[0].series_title}</a>
          {/if}
        </h2>
        <ul>
          {#each occurrences as meeting (meeting.occurrence)}
            <li>
              <a href="/meetings/{encodeURIComponent(meeting.series)}/{encodeURIComponent(meeting.occurrence)}">{meeting.title}</a>
              <time class="muted" datetime={meeting.starts_at}>{when.format(new Date(meeting.starts_at))}</time>
            </li>
          {/each}
        </ul>
      </section>
    {/if}
  {/each}
  {#each standaloneSeries as series (series.key)}
    <section class="card series">
      <h2>
        {#if data.series}
          {series.title}
        {:else}
          <a href={href(series.key)}>{series.title}</a>
        {/if}
      </h2>
    </section>
  {/each}
  {#if !seriesGroups.length && (data.series || !standaloneSeries.length)}
    <p class="muted">{t('meetings.empty')}</p>
  {/if}
  {#if data.offset || data.result.total > data.limit}
    <nav class="chips" aria-label={t('meetings.pages')}>
      {#if data.offset > 0}
        <a href={href(data.series, Math.max(0, data.offset - data.limit))}>{t('meetings.previous')}</a>
      {/if}
      {#if data.offset + data.limit < data.result.total}
        <a href={href(data.series, data.offset + data.limit)}>{t('meetings.next')}</a>
      {/if}
    </nav>
  {/if}
</main>

<style>
  .series { padding: 14px 18px; margin: 14px 0; overflow-wrap: anywhere; }
  h2 { margin: 0 0 8px; font-size: 18px; }
  ul { margin: 0; padding-left: 20px; }
  time { margin-left: 10px; white-space: nowrap; }
</style>
