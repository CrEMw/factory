<script lang="ts">
  import { enhance } from '$app/forms';
  import { authorText } from '#lib/history';
  import { dateFormat, t } from '#lib/i18n/index';

  let { data, form } = $props();

  const when = dateFormat({ dateStyle: 'medium', timeStyle: 'short' });
  const title = $derived(t('tickets.version.title', { code: data.code }));
</script>

<svelte:head><title>{title} · {data.hubName}</title></svelte:head>

<main>
  <p><a href="/t/{encodeURIComponent(data.code)}"><code>{data.code}</code> {data.summary}</a></p>
  <h1>{title}</h1>
  <p class="muted">{t('tickets.version.by', { author: authorText(data.author), at: when.format(new Date(data.at)) })}</p>

  {#if data.before !== null}
    <p class="muted">{t('tickets.version.unknown')}</p>
    <div class="card text"><p>{data.before}</p></div>
  {:else}
    <div class="card text">
      {#each data.diff as line, i (i)}
        {#if line.kind === 'del'}<p class="del"><span class="sign" role="img" aria-label={t('tickets.version.removed')}>−</span><del>{line.text}</del></p>
        {:else if line.kind === 'ins'}<p class="ins"><span class="sign" role="img" aria-label={t('tickets.version.added')}>+</span><ins>{line.text}</ins></p>
        {:else if line.kind === 'gap'}<p class="muted">⋯</p>
        {:else}<p>{line.text}</p>{/if}
      {/each}
    </div>
  {/if}

  {#if data.restorable}
    <form method="POST" use:enhance>
      <input type="hidden" name="updated_at" value={data.updatedAt} />
      <button>{t('tickets.version.restore')}</button>
    </form>
  {/if}
  {#if form?.message}<p role="alert">{form.message}</p>{/if}
</main>

<style>
  .text {
    margin: 16px 0;
    padding: 12px 0;
    font: 13px/1.6 ui-monospace, SFMono-Regular, Menlo, monospace;
  }
  .text p {
    position: relative;
    min-height: 1.6em;
    margin: 0;
    padding: 0 16px 0 32px;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .sign {
    position: absolute;
    left: 14px;
  }
  .del {
    background: color-mix(in srgb, var(--danger) 14%, transparent);
  }
  .ins {
    background: color-mix(in srgb, var(--done) 16%, transparent);
  }
  del,
  ins {
    text-decoration: none;
  }
</style>
