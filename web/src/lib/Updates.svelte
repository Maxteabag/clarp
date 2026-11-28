<script>
  // Updates: the requests that wait for the user, as cards with a mic. Answering one by voice
  // moves to the next that waits, so several can be answered in a row; "next" skips one.
  // A card answered here stays, folded with its Undo, for the rest of the visit.
  import { untrack } from 'svelte';
  import DecisionCard from './DecisionCard.svelte';
  import { current, decisionLocal, isPending, updates, watchUpdates } from '../stores/decisions.svelte.js';
  import { t } from '../stores/i18n.svelte.js';

  let { open = false } = $props();

  $effect(() => {
    const on = open;
    untrack(() => {
      watchUpdates(on);
      if (!on) { shown = []; focusId = ''; }
    });
    return () => untrack(() => watchUpdates(false));
  });

  let shown = $state([]);
  $effect(() => {
    const fresh = updates.items;
    untrack(() => {
      const byId = new Map(fresh.map(i => [i.decision_id, i]));
      const next = [];
      const seen = new Set();
      for (const old of shown) {
        const now = byId.get(old.decision_id);
        if (now) next.push(now);
        else if (decisionLocal.byId[old.decision_id]?.answer || answeredHere(old)) next.push(old);
        else continue;
        seen.add(old.decision_id);
      }
      for (const item of fresh) if (!seen.has(item.decision_id)) next.push(item);
      shown = next;
    });
  });

  function answeredHere(item) {
    const record = decisionLocal.byId[item.decision_id]?.decision;
    return !!record && !isPending(record);
  }

  function waiting(item) {
    return isPending(current(item)) && !decisionLocal.byId[item.decision_id]?.answer;
  }

  let focusId = $state('');
  function voiced(item, said) {
    if (said.command === 'cancel') { focusId = ''; return; }
    if (said.answered || said.command === 'next') {
      const at = shown.findIndex(i => i.decision_id === item.decision_id);
      const after = shown.slice(at + 1).find(waiting) || shown.slice(0, Math.max(0, at)).find(waiting);
      focusId = after ? after.decision_id : '';
    }
  }

  let count = $derived(shown.filter(waiting).length);
</script>

{#if shown.length}
  <section class="overview-section updates-section" aria-labelledby="updates-title">
    <div class="overview-section-head">
      <div><h2 id="updates-title">{t('updates.title')}</h2></div>
      {#if count}<span>{count}</span>{/if}
    </div>
    <div class="updates-cards">
      {#each shown as item (item.decision_id)}
        <div class="updates-card">
          {#if item.agent_name}<div class="updates-from">{item.agent_name}</div>{/if}
          <DecisionCard decision={item} title={item.title} voice={true} focused={focusId === item.decision_id}
                        onVoice={said => voiced(item, said)} />
        </div>
      {/each}
    </div>
  </section>
{/if}
