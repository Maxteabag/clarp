<script>
  // One request card (approval, single choice or typed input), the same in the chat and in
  // Updates. One tap on an option or yes/no sends it, and the card folds to one line with Undo
  // while the Host holds the answer. The last row takes the user's own words. In Updates a mic
  // button answers by voice: hold, speak, release; the Host says what was meant
  // (stores/decisions.svelte.js).
  import { onDestroy, tick } from 'svelte';
  import { slide, fade } from 'svelte/transition';
  import { cubicOut } from 'svelte/easing';
  import { t } from '../stores/i18n.svelte.js';
  import {
    allowsOwnText, answerDecision, answerOf, current, decisionLocal, dismissDecision,
    endedWithout, isPending, lastUndoable, letter, matchSpoken, setDraft, undoDecision, undoUntil,
  } from '../stores/decisions.svelte.js';
  import { holdClip } from '../stores/mic.svelte.js';

  let { decision: row, title = '', voice = false, focused = false, onVoice = null } = $props();

  let d = $derived(current(row));
  let id = $derived(d ? d.decision_id : '');
  let entry = $derived(id ? decisionLocal.byId[id] : null);
  let type = $derived(d && d.response_type ? d.response_type : 'approval');
  let options = $derived(d && Array.isArray(d.options) ? d.options : []);
  let localAnswer = $derived(entry ? entry.answer : null);
  let open = $derived(isPending(d) && !localAnswer);
  let ended = $derived(open || localAnswer ? '' : endedWithout(d));
  let line = $derived(localAnswer ? lineOf(localAnswer) : (open ? null : answerOf(d)));
  let ownText = $derived(allowsOwnText(d));
  let question = $derived((d && d.question) || title || '');

  // ---- the undo window: the button shows while it can succeed, fading as it ends ----------
  let now = $state(Date.now());
  let until = $derived(line ? undoUntil(d) : 0);
  let undoLeft = $derived(Math.max(0, until - now));
  let undoTimer = 0;
  $effect(() => {
    clearTimeout(undoTimer);
    if (until > Date.now()) undoTimer = setTimeout(() => { now = Date.now(); }, until - Date.now() + 20);
  });

  function lineOf(answer) {
    if (answer.choice) {
      return answer.choice === 'accepted'
        ? { kind: 'approval', badge: '✓', label: d.yes_label || t('form.yes') }
        : { kind: 'approval', badge: '✕', label: d.no_label || t('form.no') };
    }
    if (answer.option_id) {
      const at = options.findIndex(o => o.id === answer.option_id);
      return { kind: 'option', badge: at >= 0 ? letter(at) : '', label: at >= 0 ? options[at].label : answer.option_id };
    }
    return { kind: 'text', text: answer.text };
  }

  function lineText(l) {
    if (l.kind === 'text') return t('card.you_answered', { answer: `«${l.text}»` });
    return t('card.you_chose', { answer: l.kind === 'option' && l.badge ? `${l.badge} · ${l.label}` : l.label });
  }

  // ---- answering ---------------------------------------------------------------------------
  let pressed = $state('');
  let note = $state('');
  let noteTimer = 0;
  function say(words, ms = 2000) {
    note = words;
    clearTimeout(noteTimer);
    if (ms) noteTimer = setTimeout(() => { note = ''; }, ms);
  }

  async function send(answer, key, transcript = '') {
    if (!d || pressed || !open) return false;
    pressed = key;
    try { navigator.vibrate?.(8); } catch (_) {}
    await new Promise(r => setTimeout(r, 150));
    const result = await answerDecision(d, answer, { transcript });
    pressed = '';
    if (!result.ok && result.error === 'failed') say(t('form.send_failed'), 4000);
    return result.ok;
  }

  // The text typed lives in the store: it survives a redraw, and comes back after an undo.
  let draft = $derived((id && decisionLocal.byId[id]?.draft) || '');
  function typed(e) {
    setDraft(id, e.currentTarget.value);
    grow(e.currentTarget);
  }
  function grow(area) {
    if (!area || area.tagName !== 'TEXTAREA') return;
    area.style.height = 'auto';
    area.style.height = Math.min(area.scrollHeight, 4 * 22 + 26) + 'px';
  }
  async function sendOwn() {
    const text = draft.trim();
    if (!text) return;
    if (await send({ text }, 'own')) setDraft(id, '');
  }
  function ownKeys(e) {
    e.stopPropagation();
    if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) { e.preventDefault(); sendOwn(); }
    if (e.key === 'Escape') e.currentTarget.blur();
  }

  async function undo() {
    const result = await undoDecision(d);
    if (!result.ok) say(result.error === 'too_late' ? t('card.too_late') : t('form.send_failed'));
  }

  let dismissing = $state(false);
  async function dismiss() {
    if (dismissing) return;
    dismissing = true;
    await dismissDecision(d);
    dismissing = false;
  }

  // ---- context: four lines, then Show more ------------------------------------------------
  let contextEl = $state(null);
  let longContext = $state(false);
  let expanded = $state(false);
  $effect(() => {
    if (!contextEl || expanded) return;
    d && d.context;
    tick().then(() => { if (contextEl) longContext = contextEl.scrollHeight > contextEl.clientHeight + 2; });
  });

  // ---- voice (Updates) ---------------------------------------------------------------------
  // idle | recording | thinking
  let listening = $state('idle');
  let level = $state(0);
  let heard = $state('');
  let clip = null;
  let heldAt = 0;
  let meter = 0;
  let micEl = $state(null);
  let cardEl = $state(null);

  async function startVoice(e) {
    if (listening !== 'idle' || !open) return;
    e?.preventDefault?.();
    if (e && e.pointerId !== undefined) { try { e.currentTarget.setPointerCapture(e.pointerId); } catch (_) {} }
    heldAt = Date.now();
    listening = 'recording';
    heard = '';
    const got = await holdClip();
    if (!got) { listening = 'idle'; return; }
    clip = got;
    // Released before the microphone was ready: a tap, not a hold.
    if (heldAt === 0) { got.cancel(); listening = 'idle'; say(t('card.voice.hold')); return; }
    const loop = () => { if (!clip) return; level = clip.level(); meter = requestAnimationFrame(loop); };
    loop();
  }

  async function finishVoice() {
    if (listening !== 'recording') return;
    const tooShort = Date.now() - heldAt < 350;
    heldAt = 0;
    if (!clip) return;  // startVoice sees the release once the microphone is there
    const taking = clip;
    clip = null;
    cancelAnimationFrame(meter);
    level = 0;
    if (tooShort) { taking.cancel(); listening = 'idle'; say(t('card.voice.hold')); return; }
    listening = 'thinking';
    const text = await taking.stop();
    if (text === null) { listening = 'idle'; return; }
    if (!text) { listening = 'idle'; say(t('card.voice.heard_nothing')); return; }
    const meant = await matchSpoken(d, text);
    listening = 'idle';
    if (meant.kind === 'command') {
      if (meant.command === 'undo') {
        const last = lastUndoable();
        const record = last && decisionLocal.byId[last]?.decision;
        if (record) {
          const result = await undoDecision(record);
          if (!result.ok) say(result.error === 'too_late' ? t('card.too_late') : t('form.send_failed'));
        }
      }
      onVoice?.({ command: meant.command });
      return;
    }
    let ok = false;
    if (meant.kind === 'option' && meant.option_id) ok = await send({ option_id: meant.option_id }, 'o:' + meant.option_id, text);
    else if (meant.kind === 'approval' && (meant.choice === 'accepted' || meant.choice === 'rejected')) ok = await send({ choice: meant.choice }, meant.choice, text);
    else if (ownText) ok = await send({ text }, 'own', text);
    else { heard = text; say(t('card.voice.heard', { text }), 4000); }
    if (ok) onVoice?.({ answered: true });
  }

  function micKeyDown(e) {
    if ((e.key === ' ' || e.key === 'Enter') && !e.repeat) startVoice(e);
    e.stopPropagation();
  }
  function micKeyUp(e) {
    if (e.key === ' ' || e.key === 'Enter') { e.preventDefault(); finishVoice(); }
    e.stopPropagation();
  }

  $effect(() => {
    if (!focused || !cardEl) return;
    cardEl.scrollIntoView?.({ block: 'nearest', behavior: 'smooth' });
    if (micEl) micEl.focus({ preventScroll: true });
  });

  // Keys pressed on the card are the card's: the app's shortcuts (Enter opens the composer,
  // letters split panes outside insert mode) never see them. Escape leaves the card.
  function cardKeys(e) {
    if (e.key === 'Escape') document.activeElement?.blur?.();
    e.stopPropagation();
  }

  onDestroy(() => {
    clearTimeout(undoTimer);
    clearTimeout(noteTimer);
    cancelAnimationFrame(meter);
    if (clip) { clip.cancel(); clip = null; }
  });
</script>

{#if d}
<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<article class="turn dc-card" class:dc-open={open} class:dc-folded={!open} class:dc-focused={focused}
         data-decision-id={id} bind:this={cardEl}
         aria-label={question} onkeydown={cardKeys}>
  {#if open}
    <div class="dc-body" out:slide={{ duration: 250, easing: cubicOut }}>
      <div class="dc-head">
        <h3 class="dc-question">{question}</h3>
        <div class="dc-tools">
          {#if voice}
            <button type="button" class="dc-mic" class:recording={listening === 'recording'} class:thinking={listening === 'thinking'}
                    bind:this={micEl} style="--dc-level:{level}"
                    aria-label={listening === 'recording' ? t('card.voice.listening') : t('card.voice.answer')}
                    title={t('card.voice.hold')}
                    onpointerdown={startVoice} onpointerup={finishVoice} onpointerleave={finishVoice} onpointercancel={finishVoice}
                    oncontextmenu={e => e.preventDefault()}
                    onkeydown={micKeyDown} onkeyup={micKeyUp}>
              <svg viewBox="0 0 24 24" aria-hidden="true"><rect x="9" y="3" width="6" height="11" rx="3"/><path d="M5.5 11a6.5 6.5 0 0 0 13 0M12 17.5V21"/></svg>
            </button>
          {/if}
          <button type="button" class="dc-dismiss" aria-label={t('card.dismiss')} title={t('card.dismiss')}
                  disabled={dismissing} onclick={dismiss}>
            <svg viewBox="0 0 24 24" aria-hidden="true"><path d="m7 7 10 10M17 7 7 17"/></svg>
          </button>
        </div>
      </div>
      {#if d.context}
        <p class="dc-context" class:expanded bind:this={contextEl}>{d.context}</p>
        {#if longContext || expanded}
          <button type="button" class="dc-more" onclick={() => expanded = !expanded}>{expanded ? t('card.less') : t('card.more')}</button>
        {/if}
      {/if}

      {#if type === 'approval'}
        <div class="dc-options">
          {#each [['accepted', '✓', d.yes_label || t('form.yes')], ['rejected', '✕', d.no_label || t('form.no')]] as [choice, glyph, label] (choice)}
            <button type="button" class="dc-option" class:pressed={pressed === choice} disabled={!!pressed}
                    aria-label={label} onclick={() => send({ choice }, choice)}>
              <span class="dc-badge dc-glyph" class:yes={choice === 'accepted'}>{glyph}</span>
              <span class="dc-label">{label}</span>
              {#if pressed === choice}<span class="dc-check" aria-hidden="true">✓</span>{/if}
            </button>
          {/each}
        </div>
      {:else if type === 'single_choice'}
        <div class="dc-options">
          {#each options as option, i (option.id)}
            <button type="button" class="dc-option" class:pressed={pressed === 'o:' + option.id} disabled={!!pressed}
                    aria-label={t('card.option_a11y', { letter: letter(i), label: option.label })}
                    onclick={() => send({ option_id: option.id }, 'o:' + option.id)}>
              <span class="dc-badge">{letter(i)}</span>
              <span class="dc-label">
                <span class="dc-label-text">{option.label}</span>
                {#if option.description}<span class="dc-desc">{option.description}</span>{/if}
              </span>
              {#if d.recommended_option_id === option.id && pressed !== 'o:' + option.id}<span class="dc-pill">{t('card.recommended')}</span>{/if}
              {#if pressed === 'o:' + option.id}<span class="dc-check" aria-hidden="true">✓</span>{/if}
            </button>
          {/each}
        </div>
      {/if}

      {#if ownText}
        <div class="dc-own" class:has-text={!!draft.trim()} class:pressed={pressed === 'own'}>
          {#if type === 'text_input' && d.input_hint === 'one_time_code'}
            <input class="dc-own-input" type="text" inputmode="numeric" autocomplete="one-time-code"
                   value={draft} placeholder={t('card.write_own')} aria-label={t('card.write_own')}
                   disabled={!!pressed} oninput={typed} onkeydown={ownKeys} />
          {:else}
            <textarea class="dc-own-input" rows="1" value={draft} placeholder={t('card.write_own')}
                      aria-label={t('card.write_own')} disabled={!!pressed} oninput={typed} onkeydown={ownKeys}></textarea>
          {/if}
          {#if draft.trim()}
            <button type="button" class="dc-send" aria-label={t('card.send')} title={t('card.send')}
                    disabled={!!pressed} onclick={sendOwn}>
              <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 19V5M6 11l6-6 6 6"/></svg>
            </button>
          {/if}
        </div>
      {/if}
      {#if note}<div class="dc-note" role="status">{note}</div>{/if}
    </div>
  {:else if line}
    <div class="dc-line" in:fade={{ duration: 180, delay: 120 }}>
      <span class="dc-line-check" aria-hidden="true">✓</span>
      <span class="dc-line-text" title={question}>{lineText(line)}</span>
      {#if undoLeft > 0}
        {#key until}
          <button type="button" class="dc-undo" style="--dc-undo-ms:{undoLeft}ms"
                  aria-label={t('card.undo_a11y')} onclick={undo}>{t('card.undo')}</button>
        {/key}
      {/if}
    </div>
    {#if entry && entry.transcript && line.kind !== 'text'}<div class="dc-transcript">«{entry.transcript}»</div>{/if}
    {#if note}<div class="dc-note" role="status">{note}</div>{/if}
  {:else if ended}
    <div class="dc-line dc-muted">
      <span class="dc-line-text">{t('card.' + ended)} · {question}</span>
    </div>
  {:else}
    <div class="dc-line dc-muted"><span class="dc-line-text">{question}</span></div>
  {/if}
</article>
{/if}
