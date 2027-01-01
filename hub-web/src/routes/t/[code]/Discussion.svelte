<script lang="ts">
  import { untrack } from 'svelte';
  import { enhance } from '$app/forms';
  import { authorText } from '#lib/history';
  import { dateFormat, t } from '#lib/i18n/index';
  import type { ActionData, PageData } from './$types';

  let { discussion, failed, signedIn, form }: { discussion: PageData['discussion']; failed: boolean; signedIn: boolean; form: ActionData } = $props();

  // Kept here: the result of another form on the page must not clear what is typed.
  let text = $state(untrack(() => form?.comment ?? ''));
  let sending = $state(false);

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
                <button class="withdraw">{t('tickets.comments.withdraw')}</button>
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
      <form class="new" method="POST" action="?/comment"
        use:enhance={({ cancel }) => {
          if (sending) return cancel();
          sending = true;
          return async ({ result, update }) => {
            await update({ reset: false });
            if (result.type === 'success') text = '';
            sending = false;
          };
        }}
      >
        <label>{t('tickets.comments.text')} <textarea name="text" rows="3" required bind:value={text}></textarea></label>
        <p class="muted small">{t('tickets.comments.hint')}</p>
        <button disabled={sending}>{t('tickets.comments.send')}</button>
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
  .withdraw {
    padding: 0;
    background: none;
    color: var(--muted);
    font-weight: 400;
    text-decoration: underline;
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
