'use client';

import { useCallback, useEffect, useMemo, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { Loader2, Pencil, RefreshCw, Trash2 } from 'lucide-react';
import { toast } from 'sonner';
import { TranscriptSegmentData } from '@/types';

export type InsightKind = 'decision' | 'action' | 'term' | 'answer';

/** A note about the meeting (see src-tauri/src/database/repositories/insight.rs). */
export interface MeetingInsight {
  id: string;
  meeting_id: string;
  kind: InsightKind;
  text: string;
  owner: string | null;
  /** Seconds from the start of the recording */
  audio_time: number | null;
  source: string | null;
  created_at: string;
}

interface MeetingInsightsResponse {
  insights: MeetingInsight[];
  generating: boolean;
}

interface NotesStatus {
  meeting_id: string;
  status: 'running' | 'done' | 'failed';
  error: string | null;
}

const KIND_STYLE: Record<InsightKind, { label: string; className: string }> = {
  decision: { label: 'Decision', className: 'bg-emerald-100 text-emerald-800 dark:bg-emerald-950 dark:text-emerald-300' },
  action: { label: 'Action item', className: 'bg-amber-100 text-amber-900 dark:bg-amber-950 dark:text-amber-300' },
  term: { label: 'Term', className: 'bg-violet-100 text-violet-800 dark:bg-violet-950 dark:text-violet-300' },
  answer: { label: 'Assistant', className: 'bg-blue-100 text-blue-800 dark:bg-blue-950 dark:text-blue-300' },
};

function formatTime(seconds: number | null): string {
  if (seconds === null) return '[--:--]';
  const total = Math.max(0, Math.floor(seconds));
  return `[${String(Math.floor(total / 60)).padStart(2, '0')}:${String(total % 60).padStart(2, '0')}]`;
}

/**
 * Which segment each insight goes after: the last one that started at or before it. Insights past the
 * loaded segments are left out while more segments can still load, so they don't pile up at the end.
 */
export function insightsBySegment(
  insights: MeetingInsight[],
  segments: TranscriptSegmentData[],
  hasMore: boolean,
): Map<string, MeetingInsight[]> {
  const sorted = [...segments].sort((a, b) => a.timestamp - b.timestamp);
  const placed = new Map<string, MeetingInsight[]>();
  for (const insight of insights) {
    if (insight.audio_time === null || sorted.length === 0) continue;
    let index = -1;
    for (let i = 0; i < sorted.length && sorted[i].timestamp <= insight.audio_time; i++) index = i;
    if (index < 0) index = 0;
    if (index === sorted.length - 1 && hasMore) continue;
    const id = sorted[index].id;
    placed.set(id, [...(placed.get(id) ?? []), insight]);
  }
  return placed;
}

/** The meeting's notes and assistant answers, kept fresh while notes are being written. */
export function useMeetingInsights(meetingId?: string) {
  const [insights, setInsights] = useState<MeetingInsight[]>([]);
  const [generating, setGenerating] = useState(false);

  const refresh = useCallback(async () => {
    if (!meetingId) return;
    try {
      const response = await invoke<MeetingInsightsResponse>('get_meeting_insights', { meetingId });
      setInsights(response.insights);
      setGenerating(response.generating);
    } catch (error) {
      console.error('Failed to load meeting notes:', error);
    }
  }, [meetingId]);

  useEffect(() => {
    refresh();
    const unlisten = listen<NotesStatus>('meeting-notes-status', ({ payload }) => {
      if (payload.meeting_id !== meetingId) return;
      setGenerating(payload.status === 'running');
      if (payload.status === 'failed') {
        toast.error('Could not write the meeting notes', { description: payload.error ?? undefined });
      }
      if (payload.status !== 'running') refresh();
    });
    return () => {
      unlisten.then(fn => fn());
    };
  }, [meetingId, refresh]);

  const regenerate = useCallback(async () => {
    if (!meetingId) return;
    try {
      await invoke('regenerate_meeting_notes', { meetingId });
      setGenerating(true);
    } catch (error) {
      toast.error('Could not write the meeting notes', { description: String(error) });
    }
  }, [meetingId]);

  const edit = useCallback(async (id: string, text: string) => {
    await invoke('update_meeting_insight', { meetingId, id, text });
  }, [meetingId]);

  const remove = useCallback(async (id: string) => {
    await invoke('delete_meeting_insight', { meetingId, id });
  }, [meetingId]);

  return { insights, generating, regenerate, edit, remove };
}

function KindTag({ kind }: { kind: InsightKind }) {
  const style = KIND_STYLE[kind] ?? KIND_STYLE.answer;
  return (
    <span className={`flex-shrink-0 rounded px-1.5 py-0.5 text-[11px] font-semibold uppercase tracking-wide ${style.className}`}>
      {style.label}
    </span>
  );
}

function insightLine(insight: MeetingInsight): string {
  const owner = insight.owner ? ` (${insight.owner})` : '';
  const source = insight.source ? ` · ${insight.source}` : '';
  return `${insight.text}${owner}${source}`;
}

/** One note shown inside the transcript, editable in place. */
export function InsightMarker({
  insight,
  onEdit,
  onDelete,
}: {
  insight: MeetingInsight;
  onEdit: (id: string, text: string) => Promise<void>;
  onDelete: (id: string) => Promise<void>;
}) {
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(insight.text);

  const save = async () => {
    if (!draft.trim()) return;
    try {
      await onEdit(insight.id, draft);
      setEditing(false);
    } catch (error) {
      toast.error('Could not save the note', { description: String(error) });
    }
  };

  return (
    <div className="mb-3 ml-[58px] flex items-start gap-2 rounded-lg border border-border bg-muted/60 px-3 py-2">
      <KindTag kind={insight.kind} />
      {editing ? (
        <div className="flex flex-1 flex-col gap-2">
          <textarea
            value={draft}
            onChange={e => setDraft(e.target.value)}
            rows={2}
            aria-label="Note text"
            className="w-full resize-y rounded-md border border-input bg-background px-2 py-1 text-sm"
          />
          <div className="flex gap-2">
            <button type="button" onClick={save} className="rounded-md bg-foreground px-3 py-1 text-xs font-medium text-background">
              Save
            </button>
            <button type="button" onClick={() => { setDraft(insight.text); setEditing(false); }} className="rounded-md border border-input px-3 py-1 text-xs">
              Cancel
            </button>
          </div>
        </div>
      ) : (
        <p className="flex-1 text-sm leading-relaxed text-foreground">{insightLine(insight)}</p>
      )}
      {!editing && (
        <div className="flex flex-shrink-0 gap-1">
          <button type="button" aria-label="Edit note" onClick={() => setEditing(true)} className="rounded p-1 text-muted-foreground hover:bg-muted">
            <Pencil size={14} />
          </button>
          <button
            type="button"
            aria-label="Delete note"
            onClick={() => onDelete(insight.id).catch(error => toast.error('Could not delete the note', { description: String(error) }))}
            className="rounded p-1 text-muted-foreground hover:bg-muted"
          >
            <Trash2 size={14} />
          </button>
        </div>
      )}
    </div>
  );
}

/** The meeting notes at a glance, above the transcript. */
export function MeetingNotesBlock({
  insights,
  generating,
  onRegenerate,
  height,
  blockRef,
}: {
  insights: MeetingInsight[];
  generating: boolean;
  onRegenerate: () => void;
  /** Height chosen by dragging; without it the block takes up to 45% of the panel */
  height?: number | null;
  blockRef?: React.Ref<HTMLElement>;
}) {
  const notes = useMemo(() => insights.filter(i => i.kind !== 'answer'), [insights]);
  const answers = insights.length - notes.length;
  if (notes.length === 0 && answers === 0 && !generating) {
    return (
      <div className="flex items-center justify-between gap-2 border-b border-border px-4 py-2 text-xs text-muted-foreground">
        <span>No meeting notes yet.</span>
        <button type="button" onClick={onRegenerate} className="inline-flex items-center gap-1 hover:text-foreground">
          <RefreshCw size={12} /> Write notes
        </button>
      </div>
    );
  }
  return (
    <section
      ref={blockRef}
      aria-label="Meeting notes"
      style={height ? { height } : undefined}
      className={`flex flex-shrink-0 flex-col gap-2 overflow-y-auto px-4 py-3 ${height ? '' : 'max-h-[45%]'}`}
    >
      <div className="flex items-center justify-between gap-2">
        <h3 className="text-sm font-semibold">Meeting notes</h3>
        <div className="flex items-center gap-3 text-xs text-muted-foreground">
          {answers > 0 && <span>{answers} assistant {answers === 1 ? 'answer' : 'answers'}</span>}
          {generating ? (
            <span className="inline-flex items-center gap-1"><Loader2 size={12} className="animate-spin" /> Writing notes…</span>
          ) : (
            <button type="button" onClick={onRegenerate} className="inline-flex items-center gap-1 hover:text-foreground">
              <RefreshCw size={12} /> Regenerate
            </button>
          )}
        </div>
      </div>
      {notes.map(note => (
        <div key={note.id} className="flex items-start gap-2 text-sm">
          <KindTag kind={note.kind} />
          <span className="flex-1 leading-relaxed">{insightLine(note)}</span>
          <span className="flex-shrink-0 text-xs text-muted-foreground">{formatTime(note.audio_time)}</span>
        </div>
      ))}
    </section>
  );
}
