import * as stylex from '@stylexjs/stylex';
import {useEffect, useMemo, useRef, useState} from 'react';

import {messageAnchorId, messageExcerpt} from '../lib/thread';
import type {Message} from '../lib/types';
import {peek, rail, tick} from './ThreadSpine.styles';

interface Props {
  messages: Message[];
  isLive?: boolean;
  /** Reopens the browser panel. Set only once this conversation has browsed.
   *  The rail carries it because the browser outlives the turn that opened it
   *  — closing the panel must not strand you with no way back. */
  onOpenBrowser?: () => void;
  /** Scrolls the thread to a turn. Owned by the route: it holds the scroller
   *  and the pin-to-bottom flag a jump has to release. */
  onJump: (messageId: string) => void;
}

// The rail is a *map of the conversation*: one tick per turn, in order. A tick
// jumps the thread to its turn; pointing at one shows the turn's opening words.

type SpineKind = 'user' | 'assistant' | 'blocked' | 'error';

function messageKind(message: Message): SpineKind {
  if (message.role === 'user') return 'user';
  if (message.status === 'blocked') return 'blocked';
  if (message.status === 'error') return 'error';
  return 'assistant';
}

const KIND_LABEL: Record<SpineKind, string> = {
  user: 'You',
  assistant: 'Assistant',
  blocked: 'Blocked',
  error: 'Failed',
};

export function ThreadSpine({messages, isLive = false, onOpenBrowser, onJump}: Props) {
  const trackRef = useRef<HTMLDivElement | null>(null);

  // Which turn the reader is actually looking at, so the rail reads as a
  // position indicator and not just a list. Driven by the anchors the bubbles
  // render, since the thread scroller is owned by the route, not by us.
  const [activeId, setActiveId] = useState<string | null>(null);
  const ids = useMemo(() => messages.map((m) => m.id), [messages]);

  useEffect(() => {
    const anchors = ids
      .map((id) => document.getElementById(messageAnchorId(id)))
      .filter((el): el is HTMLElement => el !== null);
    if (anchors.length === 0) return;

    // Topmost intersecting turn wins: while a long answer fills the viewport
    // it stays selected, and the rail does not flicker between neighbours.
    const seen = new Set<string>();
    const observer = new IntersectionObserver(
      (entries) => {
        for (const e of entries) {
          if (e.isIntersecting) seen.add(e.target.id);
          else seen.delete(e.target.id);
        }
        const first = anchors.find((el) => seen.has(el.id));
        if (first) setActiveId(first.id.replace(/^msg-/, ''));
      },
      {rootMargin: '-45% 0px -45% 0px'},
    );
    anchors.forEach((el) => observer.observe(el));
    return () => observer.disconnect();
  }, [ids]);

  // Newest turn is at the bottom; follow it while the run is live.
  useEffect(() => {
    if (!isLive) return;
    const el = trackRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [messages.length, isLive]);

  // The popup is fixed-positioned from the tick's own rect: the track scrolls,
  // so a popup nested inside it would be clipped at the rail's edge.
  const [peeked, setPeeked] = useState<{top: number; message: Message} | null>(null);

  function showPeek(el: HTMLElement, message: Message) {
    const r = el.getBoundingClientRect();
    setPeeked({top: r.top + r.height / 2, message});
  }

  function jumpTo(id: string) {
    onJump(id);
    setActiveId(id);
  }

  return (
    <nav
      {...stylex.props(rail.root)}
      aria-label={`Conversation map — ${messages.length} message${messages.length === 1 ? '' : 's'}`}
    >
      <div {...stylex.props(rail.track)} ref={trackRef} onScroll={() => setPeeked(null)}>
        <div {...stylex.props(rail.ticks)}>
          {messages.map((m) => {
            const kind = messageKind(m);
            const current = m.id === activeId;
            return (
              <button
                key={m.id}
                {...stylex.props(tick.hit)}
                onClick={() => jumpTo(m.id)}
                onMouseEnter={(e) => showPeek(e.currentTarget, m)}
                onFocus={(e) => showPeek(e.currentTarget, m)}
                onMouseLeave={() => setPeeked(null)}
                onBlur={() => setPeeked(null)}
                aria-label={`Jump to ${KIND_LABEL[kind]} message`}
                aria-current={current ? 'true' : undefined}
              >
                <span
                  {...stylex.props(tick.line, lineForKind(kind), current && tick.current)}
                  aria-hidden="true"
                />
              </button>
            );
          })}
          {isLive && (
            <span {...stylex.props(tick.hit, tick.pending)} aria-label="Replying">
              <span {...stylex.props(tick.line, tick.live)} aria-hidden="true" />
            </span>
          )}
        </div>
      </div>

      {onOpenBrowser && (
        <button
          {...stylex.props(rail.browser)}
          onClick={onOpenBrowser}
          title="Watch the browser"
          aria-label="Open the browser panel"
        >
          <svg
            width="14"
            height="14"
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            strokeWidth="2"
            strokeLinecap="round"
            strokeLinejoin="round"
            aria-hidden="true"
          >
            <circle cx="12" cy="12" r="10" />
            <line x1="2" y1="12" x2="22" y2="12" />
            <path d="M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z" />
          </svg>
        </button>
      )}

      {peeked && (
        <div
          {...stylex.props(peek.card)}
          style={{top: clampPeek(peeked.top)}}
          role="tooltip"
          aria-hidden="true"
        >
          {messageExcerpt(peeked.message.content, 120) || KIND_LABEL[messageKind(peeked.message)]}
        </div>
      )}
    </nav>
  );
}

/** Keep the popup on screen when a tick sits near either edge. */
function clampPeek(centerY: number): number {
  const half = 24;
  return Math.min(Math.max(centerY, half + 8), window.innerHeight - half - 8);
}

/** Turn kind → tick colour. Declared beside the styles it selects from. */
function lineForKind(kind: SpineKind) {
  switch (kind) {
    case 'user':
      return tick.user;
    case 'blocked':
      return tick.blocked;
    case 'error':
      return tick.error;
    default:
      return tick.assistant;
  }
}
