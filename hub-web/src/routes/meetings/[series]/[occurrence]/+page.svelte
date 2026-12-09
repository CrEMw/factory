<script lang="ts">
  import { dateFormat, t } from '#lib/i18n/index';
  import type { MeetingProperty } from '#lib/server/meetings';

  let { data } = $props();
  const meeting = $derived(data.meeting);
  const when = dateFormat({ dateStyle: 'medium', timeStyle: 'short' });
  const activeCapture = $derived(meeting.captures.find((capture) => capture.id === data.captureId ||
    capture.node_id === data.captureId || capture.parts?.some((part) => part.node_id === data.captureId)) ??
    meeting.captures.find((capture) => capture.parts) ?? meeting.captures[0]);
  const activeIndex = $derived(meeting.captures.indexOf(activeCapture));
  const lastSegment = $derived(activeCapture?.segment_count ?? 0);
  const source = $derived(sourceHref(meeting.source_url));
  const ticketAnnotations = $derived(meeting.ticket_annotations.filter((annotation) => annotation.properties.length));

  function sourceHref(raw: string | null) {
    if (!raw) return null;
    try {
      const url = new URL(raw);
      return ['https:', 'http:'].includes(url.protocol) && !url.username && !url.password ? url.href : null;
    } catch {
      return null;
    }
  }

  function segmentHref(offset: number, capture = activeCapture?.node_id ?? activeCapture?.id) {
    const query = new URLSearchParams({ transcript: '1', segment_offset: String(offset) });
    if (capture) query.set('capture', capture);
    return `?${query}`;
  }

  function evidencePosition(capture: string, segment: number) {
    const index = meeting.captures.findIndex((row) => row.id === capture ||
      row.parts?.some((part) => part.external_id === capture));
    if (index < 0) return { href: segmentHref(0), segment: segment + 1 };
    const target = meeting.captures[index];
    const part = target.parts?.find((part) => part.external_id === capture);
    const logicalIndex = segment + (part?.segment_offset ?? 0);
    const offset = Math.floor(logicalIndex / data.limit) * data.limit;
    return { href: `${segmentHref(offset, target.node_id ?? target.id)}#capture-${index}-segment-${logicalIndex}`,
      segment: logicalIndex + 1 };
  }

  function elapsed(ms: number) {
    const seconds = Math.floor(ms / 1000);
    return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, '0')}`;
  }
</script>

{#snippet properties(rows: MeetingProperty[])}
  <dl>
    {#each rows as property (property.key)}
      <dt>{property.key}</dt>
      <dd>{typeof property.value === 'string' ? property.value : JSON.stringify(property.value)}</dd>
    {/each}
  </dl>
{/snippet}

<svelte:head><title>{meeting.title} · {data.hubName}</title></svelte:head>

<main>
  <p class="crumbs">
    <a href="/meetings">{t('meetings.title')}</a> /
    <a href="/meetings?series={encodeURIComponent(meeting.series)}">{meeting.series_title}</a>
  </p>
  <h1>{meeting.title}</h1>
  <p class="muted">
    <time datetime={meeting.starts_at}>{when.format(new Date(meeting.starts_at))}</time>
    {#if meeting.ends_at}– <time datetime={meeting.ends_at}>{when.format(new Date(meeting.ends_at))}</time>{/if}
    {#if source}
      · <a href={source} rel="noreferrer">{t('meetings.source')}</a>
    {/if}
  </p>

  {#if meeting.series_properties.length}
    <section class="card">
      <h2>{t('meetings.seriesProperties')}</h2>
      {@render properties(meeting.series_properties)}
    </section>
  {/if}
  {#if meeting.properties.length}
    <section class="card">
      <h2>{t('meetings.properties')}</h2>
      {@render properties(meeting.properties)}
    </section>
  {/if}
  {#if meeting.ticket_links.length}
    <section class="card">
      <h2>{t('meetings.ticketLinks')}</h2>
      <ul>
        {#each meeting.ticket_links as link}
          {@const evidence = evidencePosition(link.capture_id, link.segment_index)}
          <li>
            <a href="/t/{encodeURIComponent(link.code)}">{link.legacy_id}</a>
            <span class="muted">{t(`meetings.relation.${link.relation}`)}</span>
            · <a href={evidence.href} data-sveltekit-preload-data="false">
              {t('meetings.evidence', { segment: evidence.segment })}
            </a>
          </li>
        {/each}
      </ul>
    </section>
  {/if}

  {#if ticketAnnotations.length}
    <section class="card">
      <h2>{t('meetings.ticketAnnotations')}</h2>
      {#each ticketAnnotations as annotation (annotation.code)}
        <h3><a href="/t/{encodeURIComponent(annotation.code)}">{annotation.legacy_id}</a></h3>
        {@render properties(annotation.properties)}
      {/each}
    </section>
  {/if}

  <section class="card">
    <h2>{t('meetings.transcript')}</h2>
    {#if !meeting.captures.some((capture) => capture.segment_count > 0)}
      <p class="muted">{t('meetings.noTranscript')}</p>
    {:else if !data.showTranscript}
      <a href={segmentHref(0)} data-sveltekit-preload-data="false">{t('meetings.showTranscript')}</a>
    {:else if activeCapture}
      {@const capture = activeCapture}
      {#if meeting.captures.length > 1}
        <nav class="chips" aria-label={t('meetings.transcript')}>
          {#each meeting.captures as capture (capture.id)}
            <a href={segmentHref(0, capture.node_id ?? capture.id)} aria-current={capture.id === activeCapture.id ? 'page' : undefined}
              data-sveltekit-preload-data="false">{capture.source}</a>
          {/each}
        </nav>
      {/if}
      <h3>{capture.source}</h3>
      {#if capture.properties?.length}{@render properties(capture.properties)}{/if}
      {#if capture.parts && capture.parts.length > 1}
        <details>
          <summary>{t('meetings.sourceParts')}</summary>
          <ul>
            {#each capture.parts as part (part.node_id)}
              <li>
                <code>{part.node_id}</code> · <code>{part.external_id}</code>
                {#if part.properties.length}{@render properties(part.properties)}{/if}
              </li>
            {/each}
          </ul>
        </details>
      {/if}
      {#if capture.segments?.length}
        <p class="muted">{t('meetings.segmentRange', {
          from: data.offset + 1,
          to: data.offset + capture.segments.length,
          total: capture.segment_count
        })}</p>
        <ol start={data.offset + 1}>
          {#each capture.segments as segment, i}
            <li id="capture-{activeIndex}-segment-{data.offset + i}">
              <span class="muted">{elapsed(segment.timeline_start_ms ?? segment.start_ms)}</span>
              <strong>{segment.speaker || t('meetings.unknownSpeaker')}</strong>
              {#if segment.timeline_start_ms != null && segment.timeline_start_ms !== segment.start_ms}
                <span class="muted"> · {t('meetings.sourceTime', { time: elapsed(segment.start_ms) })}</span>
              {/if}
              <p class="speech">{segment.text}</p>
              {#if segment.properties?.length}{@render properties(segment.properties)}{/if}
            </li>
          {/each}
        </ol>
      {:else}
        <p class="muted">{t('meetings.noTranscript')}</p>
      {/if}
      {#if data.offset || lastSegment > data.limit}
        <nav class="chips" aria-label={t('meetings.transcriptPages')}>
          {#if data.offset > 0}
            <a href={segmentHref(Math.max(0, data.offset - data.limit))} data-sveltekit-preload-data="false">{t('meetings.previous')}</a>
          {/if}
          {#if data.offset + data.limit < lastSegment}
            <a href={segmentHref(data.offset + data.limit)} data-sveltekit-preload-data="false">{t('meetings.next')}</a>
          {/if}
        </nav>
      {/if}
    {/if}
  </section>
</main>

<style>
  .card { padding: 14px 18px; margin: 14px 0; overflow-wrap: anywhere; }
  h2 { margin: 0 0 8px; font-size: 18px; }
  h3 { margin: 14px 0 6px; font-size: 16px; }
  dl { display: grid; grid-template-columns: minmax(8em, 1fr) 3fr; gap: 4px 12px; margin: 0; }
  dt { font-weight: 600; }
  dd { margin: 0; }
  ul, ol { margin: 0; padding-left: 20px; }
  li + li { margin-top: 6px; }
  .speech { white-space: pre-wrap; margin: 0; }
  nav { margin-top: 12px; }
</style>
