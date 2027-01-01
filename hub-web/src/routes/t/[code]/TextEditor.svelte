<script lang="ts">
  import { untrack } from 'svelte';
  import { enhance } from '$app/forms';
  import { t } from '#lib/i18n/index';
  import type { Ticket } from '#lib/server/hub';
  import type { ActionData } from './$types';

  let { ticket, version, form }: { ticket: Ticket; version: string; form: ActionData } = $props();

  // Opening the editor takes the current ticket unless something is typed; a refused save keeps what was typed.
  const current = () => ({ summary: ticket.summary, body: ticket.body, tags: ticket.tags.join(', '), version });
  let editing = $state(untrack(() => !!form?.edit));
  let typed = $state(untrack(() => !!form?.edit));
  let draft = $state(untrack(() => form?.edit ?? current()));
</script>

<details class="card" bind:open={editing} ontoggle={(e) => e.currentTarget.open && !typed && (draft = current())}>
  <summary>{t('tickets.edit.title')}</summary>
  <form
    method="POST"
    action="?/edit"
    oninput={() => (typed = true)}
    use:enhance={() => async ({ result, update }) => {
      await update({ reset: false });
      if (result.type === 'success') editing = typed = false;
    }}
  >
    <!-- The version that was opened, not the latest: the other forms reload the page data while the text is edited. -->
    <input type="hidden" name="version" value={draft.version} />
    <label>{t('tickets.field.summary')} <input name="summary" required autocomplete="off" bind:value={draft.summary} /></label>
    <label>{t('tickets.index.body')} <textarea name="body" rows="16" bind:value={draft.body}></textarea></label>
    <label>{t('tickets.edit.tags')} <input name="tags" autocomplete="off" bind:value={draft.tags} /></label>
    <button>{t('tickets.common.save')}</button>
    {#if form?.editMessage}<p role="alert">{form.editMessage}</p>{/if}
  </form>
</details>
{#if form?.editSaved}<p class="muted" role="status">{t('tickets.common.saved')}</p>{/if}

<style>
  summary {
    padding: 12px 16px;
    cursor: pointer;
    font-weight: 600;
  }
  form {
    display: grid;
    gap: 12px;
    padding: 16px;
  }
</style>
