// The web's request cards (Host contract 228): what an answer sends, holding it for Undo only
// where the Host can, taking it back, the user's own words kept as written, approvals that take
// own words only where the Host says so, and spoken answers matched by the Host with the app's
// own command words. Also which native forms answer on one tap.

import { describe, it, expect, beforeEach, vi } from 'vitest';

vi.mock('../../web/src/lib/net.js', () => ({ clog() {} }));

const {
  answerDecision, allowsOwnText, current, decisionLocal, decisionFeatures, draftFor, lastUndoable,
  matchSpoken, setDecisionFeatures, undoDecision, undoUntil, UNDO_MS,
} = await import('../../web/src/stores/decisions.svelte.js');
const { oneTapOf } = await import('../../web/src/lib/render-spec-draw.js');
const { readRenderSpec } = await import('../../static/lib/render-spec.js');

let calls;
let replies;
function reply(status, body) { replies.push({ status, body }); }
beforeEach(() => {
  calls = [];
  replies = [];
  decisionLocal.byId = {};
  globalThis.fetch = vi.fn(async (path, init = {}) => {
    calls.push({ path, body: init.body ? JSON.parse(init.body) : null });
    const next = replies.shift() || { status: 200, body: {} };
    return { ok: next.status < 400, status: next.status, json: async () => next.body };
  });
});

const question = (extra = {}) => ({ decision_id: 'd1', revision: 3, status: 'pending', response_type: 'single_choice',
  options: [{ id: 'a', label: 'Frankie' }, { id: 'b', label: 'Pebble' }], allow_custom_text: true, ...extra });
const held = (extra = {}) => ({ artifact: { decision: { ...question(), revision: 4, status: 'answered', undoable: true, undo_until: Date.now() + 5000, ...extra } } });

describe('answering', () => {
  it('holds the answer for Undo only on a Host with decision_undo', async () => {
    setDecisionFeatures([]);
    reply(200, { artifact: { decision: { ...question(), revision: 4, status: 'answered' } } });
    await answerDecision(question(), { option_id: 'b' });
    expect(calls[0].path).toBe('/decisions/d1/resolve');
    expect(calls[0].body).toEqual({ expected_revision: 3, answer: { option_id: 'b' } });

    decisionLocal.byId = {};
    setDecisionFeatures(['decision_undo']);
    reply(200, held());
    await answerDecision(question(), { option_id: 'b' });
    expect(calls[1].body).toEqual({ expected_revision: 3, answer: { option_id: 'b' }, undo_ms: UNDO_MS });
    expect(undoUntil(question())).toBeGreaterThan(Date.now());
    expect(lastUndoable()).toBe('d1');
  });

  it('sends an approval as a choice and own words exactly as written', async () => {
    setDecisionFeatures(['decision_undo', 'approval_custom_text']);
    reply(200, held());
    await answerDecision(question({ response_type: 'approval' }), { choice: 'accepted' });
    expect(calls[0].body.choice).toBe('accepted');
    reply(200, held());
    await answerDecision(question({ decision_id: 'd2' }), { text: 'Ja, men vent til i morgen' });
    expect(calls[1].body.answer).toEqual({ text: 'Ja, men vent til i morgen' });
  });

  it('draws the card open again when the Host refuses', async () => {
    reply(409, { error: 'decision revision changed' });
    const result = await answerDecision(question(), { option_id: 'a' });
    expect(result).toEqual({ ok: false, error: 'changed' });
    expect(decisionLocal.byId.d1.answer).toBe(null);
  });
});

describe('undo', () => {
  it('takes the answer back with the revision the resolve gave, and returns typed words to the field', async () => {
    setDecisionFeatures(['decision_undo']);
    reply(200, held());
    await answerDecision(question(), { text: 'Pebble, but lower case' });
    reply(200, { artifact: { decision: { ...question(), revision: 5 } }, undone: true });
    const result = await undoDecision(question());
    expect(result.ok).toBe(true);
    expect(calls[1]).toEqual({ path: '/decisions/d1/undo', body: { expected_revision: 4 } });
    expect(current(question()).status).toBe('pending');
    expect(current(question()).revision).toBe(5);
    expect(draftFor('d1')).toBe('Pebble, but lower case');
    expect(lastUndoable()).toBe('');
  });

  it('says too late when the agent already has it', async () => {
    setDecisionFeatures(['decision_undo']);
    reply(200, held());
    await answerDecision(question(), { option_id: 'a' });
    reply(409, { error: 'too_late' });
    expect(await undoDecision(question())).toEqual({ ok: false, error: 'too_late' });
    expect(undoUntil({ ...question(), undoable: false })).toBe(0);
  });
});

describe('own words', () => {
  it('offers them on an approval only where the Host takes them', () => {
    const approval = question({ response_type: 'approval', allow_custom_text: true });
    setDecisionFeatures([]);
    expect(allowsOwnText(approval)).toBe(false);
    setDecisionFeatures(['approval_custom_text']);
    expect(allowsOwnText(approval)).toBe(true);
    expect(allowsOwnText({ ...approval, allow_custom_text: false })).toBe(false);
  });
  it('honours a choice that takes no own words, and always offers them for typed input', () => {
    expect(allowsOwnText(question({ allow_custom_text: false }))).toBe(false);
    expect(allowsOwnText(question())).toBe(true);
    expect(allowsOwnText(question({ response_type: 'text_input', allow_custom_text: false }))).toBe(true);
  });
});

describe('spoken answers', () => {
  it('asks the Host with the app’s command words, and sends nothing without the feature', async () => {
    setDecisionFeatures([]);
    expect(await matchSpoken(question(), ' ja, men vent ')).toEqual({ kind: 'custom', text: 'ja, men vent' });
    expect(calls).toHaveLength(0);
    setDecisionFeatures(['decision_voice_match']);
    reply(200, { kind: 'command', command: 'next' });
    expect(await matchSpoken(question(), 'next')).toEqual({ kind: 'command', command: 'next' });
    expect(calls[0].path).toBe('/decisions/d1/match');
    expect(calls[0].body).toEqual({ text: 'next', commands: { next: ['next'], undo: ['undo'], cancel: ['cancel'] } });
  });
});

describe('one-tap forms', () => {
  const form = (elements, extra = {}) => readRenderSpec({ version: 'v1', catalog: 'clarp.form', catalog_version: 1,
    answer_schema: { type: 'object', properties: { pick: { type: 'string', enum: ['x', 'y'] }, note: { type: 'string' } }, required: [] },
    submit: { intent: 'submit', label: 'Send' }, spec: { root: 'root', state: {}, elements }, ...extra }).form;
  const choice = { type: 'choice', props: { label: 'Pick', value: { $bindState: '/pick' }, options: [{ value: 'x', label: 'X' }, { value: 'y', label: 'Y' }] }, children: [] };
  it('taps a form whose only input is one choice', () => {
    const f = form({ root: { type: 'stack', props: {}, children: ['h', 'c'] }, h: { type: 'heading', props: { text: 'Hi' }, children: [] }, c: choice });
    expect(oneTapOf(f)).toMatchObject({ kind: 'choice', key: 'pick' });
  });
  it('keeps Send for two inputs', () => {
    const f = form({ root: { type: 'stack', props: {}, children: ['c', 'n'] }, c: choice,
      n: { type: 'text_field', props: { label: 'Note', value: { $bindState: '/note' } }, children: [] } });
    expect(oneTapOf(f)).toBe(null);
  });
});
