<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { invoke } from '@tauri-apps/api/core';
  import { listen } from '@tauri-apps/api/event';
  import { t } from '../lib/i18n';
  interface Row { id: string; text: string; timestampUnix: number }
  let rows = $state<Row[]>([]);
  let query = $state('');
  let error = $state('');
  let readError = $state(false);
  let generation = 0;
  let disposed = false;
  let busy = $state(false);
  // The row whose action menu is open (right-click or the More actions button).
  let menuFor = $state<string | null>(null);
  const OPERATIONS: [string, string][] = [
    ['translate', 'Translate'], ['grammarFix', 'Fix grammar'], ['rewrite', 'Rewrite'],
    ['explain', 'Explain'], ['magic', 'Magic'], ['condensePrompt', 'Condense prompt'],
  ];
  const triggers: Record<string, HTMLButtonElement> = {};
  async function openMenu(id: string, event?: Event) {
    event?.preventDefault();
    menuFor = id;
    await tick();
    document.querySelector<HTMLElement>(`[id="menu-${CSS.escape(id)}"] [role="menuitem"]`)?.focus();
  }
  function closeMenu(refocus = false) {
    const id = menuFor;
    menuFor = null;
    if (refocus && id) triggers[id]?.focus();
  }
  function menuKey(event: KeyboardEvent) {
    if (event.key === 'Escape') { event.preventDefault(); closeMenu(true); return; }
    if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp') return;
    event.preventDefault();
    const items = [...(event.currentTarget as HTMLElement).querySelectorAll<HTMLElement>('[role="menuitem"]')];
    const index = items.indexOf(document.activeElement as HTMLElement);
    const step = event.key === 'ArrowDown' ? 1 : -1;
    items[(index + step + items.length) % items.length]?.focus();
  }
  async function run(id: string, operation: string) {
    closeMenu();
    try {
      await invoke('clipboard_history_run', { id, operation });
      error = '';
    } catch { error = t("Couldn't start the operation."); }
  }
  let filtered = $derived(rows.filter(row => row.text.toLocaleLowerCase().includes(query.trim().toLocaleLowerCase())));
  async function load() {
    const request = ++generation;
    try {
      const next = await invoke<Row[]>('clipboard_history_list');
      if (disposed || request !== generation) return;
      rows = next; readError = false;
    } catch { if (!disposed && request === generation) readError = true; }
  }
  async function action(command: string, id?: string) {
    if (busy) return;
    busy = true;
    // An older read must not repaint content while the mutation is pending.
    ++generation;
    try {
      if (id) await invoke(command, { id }); else await invoke(command);
      error = '';
      await load();
    } catch {
      error = t(command === 'clipboard_history_copy' ? "Couldn't copy." : "Clipboard history couldn't be updated.");
    } finally { busy = false; }
  }
  onMount(() => {
    disposed = false;
    const outside = (event: MouseEvent) => {
      if (menuFor && !(event.target as Element | null)?.closest?.('[role="menu"], .more')) closeMenu();
    };
    window.addEventListener('click', outside);
    const registration = listen('clipboard-history://changed', () => { if (!disposed) void load(); });
    void registration.catch(() => {}).then(() => { if (!disposed) void load(); });
    return () => { window.removeEventListener('click', outside); disposed = true; ++generation; void registration.then(unlisten => unlisten()).catch(() => {}); };
  });
</script>
<section>
  <header>
    <input placeholder={t('Search clipboard history')} aria-label={t('Search clipboard history')} bind:value={query} />
    <button disabled={busy || !rows.length} onclick={() => action('clipboard_history_clear')}>{t('Clear')}</button>
  </header>
  {#if error}<p role="alert">{error}</p>{/if}
  {#if readError}<p role="status">{t("Clipboard history couldn't be read.")}</p>{/if}
  <div class="rows">
    {#if !rows.length && !readError}<p class="empty">{t('No clipboard entries yet.')}</p>{/if}
    {#if rows.length && !filtered.length}<p class="empty">{t('No matches for “%@”.', [query.trim()])}</p>{/if}
    {#each filtered as row (row.id)}
      <article oncontextmenu={event => openMenu(row.id, event)}>
        <div class="line">
          <button class="text" disabled={busy} aria-label={row.text} onclick={() => action('clipboard_history_copy', row.id)}>{row.text}</button>
          <button class="more" bind:this={triggers[row.id]} aria-label={t('More actions')} title={t('More actions')} aria-haspopup="menu" aria-expanded={menuFor === row.id} aria-controls={`menu-${row.id}`} onclick={() => (menuFor === row.id ? closeMenu() : openMenu(row.id))}>…</button>
          <button disabled={busy} onclick={() => action('clipboard_history_remove', row.id)}>{t('Delete')}</button>
        </div>
        {#if menuFor === row.id}
          <div class="menu" role="menu" tabindex="-1" id={`menu-${row.id}`} aria-label={t('More actions')} onkeydown={menuKey}>
            <button role="menuitem" disabled={busy} onclick={() => { closeMenu(); void action('clipboard_history_copy', row.id); }}>{t('Copy')}</button>
            <hr />
            {#each OPERATIONS as [operation, name] (operation)}
              <button role="menuitem" onclick={() => run(row.id, operation)}>{t(name)}</button>
            {/each}
          </div>
        {/if}
      </article>
    {/each}
  </div>
</section>
<style>
  :global(body) { margin:0; font-family:system-ui; color:CanvasText; background:Canvas; }
  section { height:100vh; display:flex; flex-direction:column; }
  header { display:flex; gap:12px; padding:12px; border-bottom:1px solid #8884; }
  input { min-width:0; flex:1; padding:6px; color:inherit; background:transparent; border:1px solid #8886; border-radius:5px; }
  button { font:inherit; color:inherit; cursor:pointer; }
  button:focus-visible { outline:2px solid Highlight; outline-offset:2px; }
  .rows { flex:1; overflow:auto; min-height:0; }
  article { padding:12px; border-bottom:1px solid #8884; }
  .line { display:flex; gap:12px; align-items:flex-start; }
  .line > button:not(.text) { flex-shrink:0; }
  .menu { display:flex; flex-direction:column; align-items:stretch; margin:8px 0 0 auto; width:max-content; min-width:180px; padding:4px; border:1px solid #8886; border-radius:6px; background:Canvas; }
  .menu button { text-align:left; border:0; background:transparent; padding:5px 10px; border-radius:4px; }
  .menu button:hover, .menu button:focus-visible { background:#8882; }
  .menu hr { width:100%; border:0; border-top:1px solid #8884; margin:4px 0; }
  .text { min-width:0; flex:1; white-space:pre-wrap; overflow-wrap:anywhere; text-align:left; border:0; padding:4px; background:transparent; max-height:180px; overflow:auto; }
  .text:hover { background:#8881; }
  .empty { text-align:center; padding:24px; color:#777; }
  p[role] { padding:0 12px; }
</style>
