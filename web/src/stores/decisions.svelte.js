// Decision and question cards (approvals, single choices, typed input): answering them, taking an
// answer back while the agent has not started on it, what a spoken answer means, and the pending
// ones the Updates list shows. Chat and Updates draw the same card from the same state here, so
// an answer given in one reads the same in the other. Wire: docs/protocol.md, Host contract 228.

import { clog } from '../lib/net.js';
import { t } from './i18n.svelte.js';

/** How long an answer is held for Undo when the Host can hold it. */
export const UNDO_MS = 6000;

export const decisionFeatures = $state({
  undo: false,           // decision_undo
  customApproval: false, // approval_custom_text
  voiceMatch: false,     // decision_voice_match
});

/** From /server-info `capabilities.features`. */
export function setDecisionFeatures(features = []) {
  const list = Array.isArray(features) ? features : [];
  decisionFeatures.undo = list.includes('decision_undo');
  decisionFeatures.customApproval = list.includes('approval_custom_text');
  decisionFeatures.voiceMatch = list.includes('decision_voice_match');
}

/**
 * What this device knows about requests beyond the rows it read: the newest request record it
 * saw (from a resolve or undo answer), the answer it just gave, and the own-answer text typed.
 * decision_id -> { decision, answer, undoUntil, transcript, draft, note }
 */
export const decisionLocal = $state({ byId: {} });

/** The last answer this device gave that may still be taken back (voice "undo"). */
let lastAnswered = '';

function local(id) {
  if (!decisionLocal.byId[id]) decisionLocal.byId[id] = { decision: null, answer: null, undoUntil: 0, transcript: '', draft: '', note: '' };
  return decisionLocal.byId[id];
}

export function draftFor(id) { return decisionLocal.byId[id]?.draft || ''; }
export function setDraft(id, text) { local(id).draft = text; }

/**
 * The request as the card should draw it: whichever of the row and what this device was told
 * last carries the higher revision.
 */
export function current(decision) {
  if (!decision) return decision;
  const mine = decisionLocal.byId[decision.decision_id]?.decision;
  return mine && Number(mine.revision) > Number(decision.revision) ? { ...decision, ...mine } : decision;
}

/** Whether the request still waits for an answer. */
export function isPending(decision) {
  return !!decision && decision.status === 'pending';
}

/** Whether the user may write their own answer on this card. */
export function allowsOwnText(decision) {
  if (!decision) return false;
  if (decision.response_type === 'text_input') return true;
  if (decision.response_type === 'approval') return decisionFeatures.customApproval && decision.allow_custom_text === true;
  return decision.allow_custom_text !== false;
}

/** The epoch ms until which an Undo can still succeed, or 0. */
export function undoUntil(decision) {
  if (!decision) return 0;
  const mine = decisionLocal.byId[decision.decision_id];
  const said = decision.undoable === true ? Number(decision.undo_until) || 0 : 0;
  return Math.max(said, mine?.undoUntil || 0);
}

/**
 * What the collapsed line says about an answered request: {kind: 'option'|'approval'|'text',
 * badge, label, text, choice}, or null while nothing is known of an answer.
 */
export function answerOf(decision) {
  if (!decision) return null;
  const options = Array.isArray(decision.options) ? decision.options : [];
  const answer = decision.answer && typeof decision.answer === 'object' ? decision.answer : null;
  if (answer && typeof answer.text === 'string') return { kind: 'text', text: answer.text };
  if (answer && answer.option_id) {
    const at = options.findIndex(o => o && o.id === answer.option_id);
    const option = options[at];
    return { kind: 'option', badge: at >= 0 ? letter(at) : '', label: option ? option.label : String(answer.option_id) };
  }
  const choice = decision.resolved_choice || decision.status;
  if (choice === 'accepted') return { kind: 'approval', choice, badge: '✓', label: decision.yes_label || t('form.yes') };
  if (choice === 'rejected') return { kind: 'approval', choice, badge: '✕', label: decision.no_label || t('form.no') };
  return null;
}

/** 'expired' | 'dismissed' | 'withdrawn' for a request that ended unanswered, else ''. */
export function endedWithout(decision) {
  if (!decision) return '';
  if (decision.status === 'expired') return 'expired';
  if (decision.status === 'cancelled') return decision.resolved_choice === 'withdrawn' ? 'withdrawn' : 'dismissed';
  return '';
}

export function letter(index) {
  return String.fromCharCode(65 + index);
}

async function post(path, body) {
  let r;
  try {
    r = await fetch(path, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });
  } catch (_) {
    return { ok: false, status: 0, data: null };
  }
  let data = null;
  try { data = await r.json(); } catch (_) {}
  return { ok: r.ok, status: r.status, data };
}

function taken(id, artifact) {
  const record = artifact && artifact.decision;
  if (record && record.decision_id === id) local(id).decision = record;
  return record;
}

/**
 * Answers a request. `answer` is {choice: 'accepted'|'rejected'} or {option_id} or {text}.
 * Resolves to {ok, error}: error 'changed' (another device answered or the request moved on),
 * 'failed' (not sent, or refused).
 */
export async function answerDecision(decision, answer, { transcript = '' } = {}) {
  const id = decision.decision_id;
  const body = { expected_revision: Number(decision.revision) || 1 };
  if (answer.choice) body.choice = answer.choice;
  else body.answer = answer.option_id ? { option_id: answer.option_id } : { text: answer.text };
  const hold = decisionFeatures.undo;
  if (hold) body.undo_ms = UNDO_MS;
  const sentAt = Date.now();
  const entry = local(id);
  // Drawn as answered at once; taken back below if the Host refuses.
  const before = { decision: entry.decision, answer: entry.answer };
  entry.answer = answer;
  entry.transcript = transcript;
  entry.note = '';
  const { ok, status, data } = await post('/decisions/' + encodeURIComponent(id) + '/resolve', body);
  if (ok && data && data.artifact) {
    const record = taken(id, data.artifact);
    // The Host's hold end, never later than the hold this device asked for.
    const until = record && record.undoable === true ? Number(record.undo_until) || 0 : 0;
    entry.undoUntil = hold && until ? Math.min(until, sentAt + UNDO_MS + 1000) : 0;
    if (entry.undoUntil) lastAnswered = id;
    clog('decision', `event=resolve id=${id} hold=${entry.undoUntil ? 1 : 0}`);
    return { ok: true };
  }
  entry.decision = before.decision;
  entry.answer = before.answer;
  entry.transcript = '';
  clog('decision', `event=resolve id=${id} outcome=refused status=${status}`);
  const changed = status === 409;
  if (changed) noteDecisionChanged(decision);
  return { ok: false, error: changed ? 'changed' : 'failed' };
}

/** Takes an answer back. Resolves to {ok} or {ok: false, error: 'too_late'|'failed'}. */
export async function undoDecision(decision) {
  const id = decision.decision_id;
  const entry = local(id);
  const shown = current(decision);
  const { ok, status, data } = await post('/decisions/' + encodeURIComponent(id) + '/undo',
    { expected_revision: Number(shown.revision) || 1 });
  if (ok && data) {
    if (data.artifact) taken(id, data.artifact);
    // The typed answer comes back into the field, as it was.
    if (entry.answer && typeof entry.answer.text === 'string') entry.draft = entry.answer.text;
    entry.answer = null;
    entry.undoUntil = 0;
    entry.transcript = '';
    if (lastAnswered === id) lastAnswered = '';
    clog('decision', `event=undo id=${id} undone=${data.undone ? 1 : 0}`);
    refreshUpdates();
    return { ok: true };
  }
  const late = status === 409 && data && data.error === 'too_late';
  if (late) entry.undoUntil = 0;
  clog('decision', `event=undo id=${id} outcome=${late ? 'too_late' : 'failed'} status=${status}`);
  return { ok: false, error: late ? 'too_late' : 'failed' };
}

/** The decision id of the last answer that may still be undone, or ''. */
export function lastUndoable() {
  const entry = lastAnswered && decisionLocal.byId[lastAnswered];
  return entry && entry.undoUntil > Date.now() ? lastAnswered : '';
}

/** Dismisses a request (the card's ×): it is cancelled, and the agent is not woken. */
export async function dismissDecision(decision) {
  const id = decision.decision_id;
  const { ok, status, data } = await post('/decisions/' + encodeURIComponent(id) + '/dismiss',
    { expected_revision: Number(current(decision).revision) || 1 });
  if (ok && data && data.artifact) taken(id, data.artifact);
  if (!ok && status === 409) noteDecisionChanged(decision);
  refreshUpdates();
  return ok;
}

/** The app's spoken command words in the chosen language, as /match takes them. */
export function commandWords() {
  return { next: [t('voice.cmd.next')], undo: [t('voice.cmd.undo')], cancel: [t('voice.cmd.cancel')] };
}

/**
 * What a transcript means for this request: {kind: 'option', option_id, label} |
 * {kind: 'approval', choice} | {kind: 'custom', text} | {kind: 'command', command}.
 * Without the Host's matching, everything said is the user's own words.
 */
export async function matchSpoken(decision, text) {
  const said = String(text || '').trim();
  if (!decisionFeatures.voiceMatch) return { kind: 'custom', text: said };
  const { ok, data } = await post('/decisions/' + encodeURIComponent(decision.decision_id) + '/match',
    { text: said, commands: commandWords() });
  if (ok && data && typeof data.kind === 'string') return data;
  return { kind: 'custom', text: said };
}

// ---- rows a request may have changed under ------------------------------------------------

const changedHandlers = new Set();
/** A card's row is stale (another device answered): whoever drew it reads it again. */
export function onDecisionChanged(fn) { changedHandlers.add(fn); return () => changedHandlers.delete(fn); }
function noteDecisionChanged(decision) {
  for (const fn of changedHandlers) { try { fn(decision); } catch (_) {} }
  refreshUpdates();
}

// ---- Updates: the requests that wait for the user -----------------------------------------

/** items: GET /attention?decision_format=2 items (pending requests, newest priority first). */
export const updates = $state({ items: [], loaded: false, open: false });

let updatesInflight = null;
let updatesAgain = false;

export async function refreshUpdates() {
  if (!updates.open) return;
  if (updatesInflight) { updatesAgain = true; return updatesInflight; }
  updatesInflight = (async () => {
    try {
      const r = await fetch('/attention?decision_format=2');
      if (!r.ok) { clog('updates', `status=${r.status}`); return; }
      const body = await r.json();
      const items = (Array.isArray(body && body.items) ? body.items : [])
        .filter(i => i && i.decision_id && (i.kind === 'decision' || i.kind === 'question'));
      updates.items = items;
      updates.loaded = true;
    } catch (_) {
      clog('updates', 'failed');
    } finally {
      updatesInflight = null;
      if (updatesAgain) { updatesAgain = false; refreshUpdates(); }
    }
  })();
  return updatesInflight;
}

/** The Updates list is on screen (or not): only then is it kept fresh. */
export function watchUpdates(open) {
  updates.open = !!open;
  if (open) refreshUpdates();
}
