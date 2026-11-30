// The cards of each open chat, drawn in its transcript: native forms (render_spec artifacts,
// issue 428) and requests (decision and question artifacts: approvals, choices, typed input).
// Rows come from GET /artifacts?session=&type=<kind>, one read per kind, and are read again when
// an artifact-updated event names the chat; each form card loads its own form when drawn.

import { clog } from '../lib/net.js';
import { onDecisionChanged } from './decisions.svelte.js';

const LIMIT = 50;
const KINDS = ['render_spec', 'decision', 'question'];

/** session -> { rows, loaded } */
export const artifactState = $state({ bySession: {} });

const inflight = new Map();
const again = new Set();

/** The card rows of a chat (newest 50 of each kind), loading them the first time. */
export function renderSpecsFor(session) {
  if (!session) return [];
  const entry = artifactState.bySession[session];
  if (!entry) { queueMicrotask(() => loadRenderSpecs(session)); return []; }
  return entry.rows;
}

export async function loadRenderSpecs(session) {
  if (!session) return;
  if (inflight.has(session)) { again.add(session); return inflight.get(session); }
  if (!artifactState.bySession[session]) artifactState.bySession[session] = { rows: [], loaded: false };
  const run = (async () => {
    try {
      const lists = await Promise.all(KINDS.map(async kind => {
        const q = new URLSearchParams({ session, type: kind, limit: String(LIMIT), order: 'created' });
        const r = await fetch('/artifacts?' + q);
        if (!r.ok) { clog('renderSpecList', `type=${kind} status=${r.status}`); return null; }
        const body = await r.json();
        return (Array.isArray(body && body.artifacts) ? body.artifacts : [])
          .filter(row => row && row.type === kind && row.session === session && !row.deleted_at);
      }));
      // A kind that could not be read keeps the rows it had.
      const had = artifactState.bySession[session]?.rows || [];
      const rows = lists.flatMap((list, i) => list || had.filter(row => row.type === KINDS[i]));
      artifactState.bySession[session] = { rows, loaded: true };
    } catch (e) {
      clog('renderSpecList', 'failed');
    } finally {
      inflight.delete(session);
      if (again.delete(session)) loadRenderSpecs(session);
    }
  })();
  inflight.set(session, run);
  return run;
}

/** An artifact-updated event: read the chat's list again when it is one we draw. */
export function noteArtifactUpdated(ev) {
  const session = ev && ev.session;
  if (session && artifactState.bySession[session]) loadRenderSpecs(session);
}

/** After a reconnect every list may be stale. */
export function refreshRenderSpecs() {
  for (const session of Object.keys(artifactState.bySession)) loadRenderSpecs(session);
}

// A card found its request answered elsewhere: read the rows again.
onDecisionChanged(() => refreshRenderSpecs());
