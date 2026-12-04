'use client'

import { useEffect, useRef, useState } from 'react'
import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import { Loader2, Send, Sparkles } from 'lucide-react'
import { Button } from '@/components/ui/button'

type MessageKind = 'answer' | 'question' | 'info' | 'error'

interface AssistantMessage {
  kind: MessageKind
  text: string
  time: string
  source: string | null
}

interface AssistantState {
  running: boolean
  busy: boolean
  status: string | null
  messages: AssistantMessage[]
}

const IDLE: AssistantState = { running: false, busy: false, status: null, messages: [] }

/** Floating window of the live meeting assistant (see src-tauri/src/assistant.rs). */
export default function AssistantPage() {
  const [state, setState] = useState<AssistantState>(IDLE)
  const [draft, setDraft] = useState('')
  const [error, setError] = useState<string | null>(null)
  const bottomRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    invoke<AssistantState>('get_assistant_state').then(setState).catch(e => setError(String(e)))
    const unlisten = listen<AssistantState>('assistant-state', event => setState(event.payload))
    return () => {
      unlisten.then(fn => fn())
    }
  }, [])

  useEffect(() => {
    bottomRef.current?.scrollIntoView({ behavior: 'smooth' })
  }, [state.messages.length, state.status])

  const run = async (command: string, args?: Record<string, unknown>) => {
    setError(null)
    try {
      await invoke(command, args)
    } catch (e) {
      setError(String(e))
    }
  }

  const ask = () => {
    const text = draft.trim()
    if (!text) return
    setDraft('')
    run('assistant_ask', { text })
  }

  const activity = state.status ?? (state.busy ? 'Thinking…' : state.running ? 'Listening…' : 'Stopped')

  return (
    <div className="flex h-screen flex-col bg-background text-foreground">
      <header className="flex items-center justify-between border-b border-border px-3 py-2">
        <div className="flex items-center gap-2 text-sm font-medium">
          <Sparkles size={16} className="text-muted-foreground" />
          Assistant
          <span className="flex items-center gap-1 text-xs font-normal text-muted-foreground">
            {(state.busy || state.status) && <Loader2 size={12} className="animate-spin" />}
            {activity}
          </span>
        </div>
        {state.running ? (
          <Button size="sm" variant="outline" onClick={() => run('stop_assistant')}>
            Stop
          </Button>
        ) : (
          <Button size="sm" variant="outline" onClick={() => run('start_assistant')}>
            Start
          </Button>
        )}
      </header>

      <p className="border-b border-border px-3 py-1.5 text-xs text-muted-foreground">
        Answers are saved to this meeting. Notes are written when it ends.
      </p>

      <main className="flex-1 space-y-3 overflow-y-auto px-3 py-3 text-sm">
        {state.messages.map((message, index) => (
          <Message key={index} message={message} />
        ))}
        <div ref={bottomRef} />
      </main>

      {error && <p className="px-3 pb-1 text-xs text-red-500">{error}</p>}

      <footer className="flex items-end gap-2 border-t border-border p-2">
        <textarea
          value={draft}
          onChange={e => setDraft(e.target.value)}
          onKeyDown={e => {
            if (e.key === 'Enter' && !e.shiftKey) {
              e.preventDefault()
              ask()
            }
          }}
          disabled={!state.running}
          rows={2}
          placeholder={state.running ? 'Ask something…' : 'Start the assistant to ask'}
          className="flex-1 resize-none rounded-md border border-input bg-background px-2 py-1 text-sm outline-none focus:border-muted-foreground disabled:opacity-50"
        />
        <Button size="icon" onClick={ask} disabled={!state.running || !draft.trim()} aria-label="Send">
          <Send size={16} />
        </Button>
      </footer>
    </div>
  )
}

function Message({ message }: { message: AssistantMessage }) {
  if (message.kind === 'info') {
    return (
      <p className="text-center text-xs text-muted-foreground">
        {message.text} · {message.time}
      </p>
    )
  }
  const styles: Record<Exclude<MessageKind, 'info'>, string> = {
    answer: 'bg-muted',
    question: 'ml-8 border border-input',
    error: 'border border-red-500/40 text-red-500',
  }
  return (
    <div className={`rounded-lg px-3 py-2 ${styles[message.kind]}`}>
      <p className="whitespace-pre-wrap break-words">{message.text}</p>
      <div className="mt-1 flex items-center justify-between gap-2">
        {message.source ? (
          <span className="truncate rounded-full border border-input px-2 py-0.5 text-[10px] text-muted-foreground">{message.source}</span>
        ) : (
          <span />
        )}
        <span className="flex-shrink-0 text-[10px] text-muted-foreground">{message.time}</span>
      </div>
    </div>
  )
}
