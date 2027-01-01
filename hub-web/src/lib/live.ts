import { invalidateAll } from '$app/navigation';

const EVERY_MS = 15_000;

/** Reloads the page data while the tab is visible and not busy. Returns the stop function, for onMount. */
export function refreshWhileVisible(busy: () => boolean = () => false): () => void {
  const wait = () => document.visibilityState !== 'visible' || busy();
  const timer = setInterval(async () => {
    if (wait()) return;
    // A failed reload replaces the page with the error page, so ask first: a restart of the hub only skips a turn.
    const answer = await fetch(location.href, { method: 'HEAD', signal: AbortSignal.timeout(EVERY_MS) }).catch(() => null);
    if (answer?.ok && !answer.redirected && !wait()) void invalidateAll();
  }, EVERY_MS);
  return () => clearInterval(timer);
}
