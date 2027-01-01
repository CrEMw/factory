<script lang="ts">
  import { enhance } from '$app/forms';
  import { authorText } from '#lib/history';
  import { dateFormat, t } from '#lib/i18n/index';
  import type { ActionData, PageData } from './$types';

  let { discussion, failed, signedIn, form }: { discussion: PageData['discussion']; failed: boolean; signedIn: boolean; form: ActionData } = $props();

  const when = dateFormat({ dateStyle: 'medium', timeStyle: 'short' });
</script>

<section class="card" id="discussion">
  <h2>{t('tickets.comments.title')}</h2>
  {#if !discussion}
    <p class="muted small" role={failed ? 'alert' : undefined}>{t(failed ? 'tickets.comments.failed' : 'tickets.comments.missing')}</p>
  {:else}
    <ol>
      {#each discussion.comments as c (c.id)}
        <li>
          <div class="meta small">
            <b>{authorText(c.author)}</b>
            {#if c.kind === 'agent'}<span class="tag">{t('tickets.history.agent')}</span>{/if}
            <time class="muted" datetime={c.at}>{when.format(new Date(c.at))}</time>
            {#if c.mine}
              <form method="POST" action="?/withdraw" use:enhance={({ cancel }) => { if (!confirm(t('tickets.comments.confirm'))) cancel(); }}>
                <input type="hidden" name="id" value={c.id} />
                <button class="ghost">{t('tickets.comments.withdraw')}</button>
              </form>
            {/if}
          </div>
          <div class="prose">{@html c.html}</div>
        </li>
      {:else}
        <li class="muted small">{t('tickets.comments.none')}</li>
      {/each}
    </ol>
    {#if !signedIn}
      <p class="muted small">{t('tickets.comments.needSession')}</p>
    {:else if discussion.writable}
      <form class="new" method="POST" action="?/comment" use:enhance>
        <label>{t('tickets.comments.text')} <textarea name="text" rows="3" required value={form?.comment ?? ''}></textarea></label>
        <p class="muted small">{t('tickets.comments.hint')}</p>
        <button>{t('tickets.comments.send')}</button>
      </form>
    {/if}
  {/if}
  {#if form?.commentMessage}<p role="alert">{form.commentMessage}</p>{/if}
</section>

<style>
  section {
    padding: 12px 16px;
  }
  h2 {
    margin: 0 0 8px;
    font-size: 15px;
  }
  ol {
    margin: 0;
    padding: 0;
    list-style: none;
    display: grid;
    gap: 14px;
  }
  li {
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .meta {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
  }
  .meta form {
    margin-left: auto;
  }
  .small {
    margin: 0;
    font-size: 13px;
  }
  .new {
    display: grid;
    gap: 8px;
    margin-top: 16px;
  }
  .new button {
    justify-self: start;
  }
</style>
