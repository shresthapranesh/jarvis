import * as stylex from '@stylexjs/stylex';
import {Link} from '@tanstack/react-router';
import {useEffect, useRef, useState} from 'react';

import {usePageTitle} from '../lib/pageTitle';
import {decodeGlobalId} from '../relay/globalId';
import {kf} from '../theme/keyframes.stylex';
import {colors, layout, radii, space, type} from '../theme/tokens.stylex';
import {FolderIcon} from './icons';
import {TimeAgo, worker} from './ui';

export type RunState = 'running' | 'waiting' | null;

interface Props {
  title: string | null;
  project: {id: string; name: string} | null;
  /** A sub-agent's conversation: the one whose agent spawned it. */
  parent?: {id: string; title?: string | null} | null;
  /** Made by retrying one of this conversation's replies. */
  forkedFrom?: {id: string; title?: string | null} | null;
  createdAt: string;
  runState: RunState;
  /** Mirrors the footer: the conversation map holds the right edge. */
  spine: boolean;
  /** The steps panel is open: the bar makes room for it, as the thread does. */
  panelOpen?: boolean;
  /** Saves a new title. Without it the title is plain text. */
  onRename?: (title: string) => Promise<void>;
}

/**
 * The conversation's name and where it lives, held above the thread so the
 * reader keeps their bearings once the first prompt has scrolled away.
 *
 * It spans the full width, title at the left edge and a hairline below, so it
 * reads as the page's bar rather than part of the thread. The model is left
 * out on purpose: the composer's picker shows it, and is always on screen.
 */
export function ConversationHeader({
  title,
  project,
  parent,
  forkedFrom,
  createdAt,
  runState,
  spine,
  panelOpen,
  onRename,
}: Props) {
  usePageTitle(title);
  return (
    <header {...stylex.props(styles.bar, spine && styles.withSpine, panelOpen && styles.withPanel)}>
      <div {...stylex.props(styles.column)}>
        {project && (
          <>
            <Link
              to="/projects/$id"
              params={{id: decodeGlobalId(project.id)}}
              {...stylex.props(styles.project)}
              title="Open project"
            >
              <FolderIcon size={12} />
              <span {...stylex.props(styles.projectName)}>{project.name}</span>
            </Link>
            <span {...stylex.props(styles.sep)} aria-hidden="true">
              /
            </span>
          </>
        )}
        {parent && (
          <>
            <Link
              to="/c/$id"
              params={{id: decodeGlobalId(parent.id)}}
              search={{}}
              {...stylex.props(styles.project)}
              title="Back to the conversation that started this sub-agent"
            >
              <span aria-hidden="true">←</span>
              <span {...stylex.props(styles.projectName)}>{parent.title ?? 'Conversation'}</span>
            </Link>
            <span {...stylex.props(styles.sep)} aria-hidden="true">
              /
            </span>
          </>
        )}
        {parent && <span {...stylex.props(worker.role)}>Sub-agent</span>}
        {forkedFrom && (
          <>
            <Link
              to="/c/$id"
              params={{id: decodeGlobalId(forkedFrom.id)}}
              search={{}}
              {...stylex.props(styles.project)}
              title="Open the conversation this was retried from"
            >
              <span aria-hidden="true">←</span>
              <span {...stylex.props(styles.projectName)}>
                {forkedFrom.title ?? 'Conversation'}
              </span>
            </Link>
            <span {...stylex.props(styles.sep)} aria-hidden="true">
              /
            </span>
          </>
        )}
        {forkedFrom && <span {...stylex.props(worker.role)}>Retry</span>}
        {onRename ? (
          <EditableTitle title={title} onRename={onRename} />
        ) : (
          <h1
            {...stylex.props(styles.title, !title && styles.titleEmpty)}
            title={title ?? undefined}
          >
            {title ?? 'New conversation'}
          </h1>
        )}
        <span {...stylex.props(styles.meta)}>
          {runState === 'running' ? (
            <span {...stylex.props(styles.state, styles.stateLive)}>
              <span {...stylex.props(styles.dot, styles.dotLive)} />
              Running
            </span>
          ) : runState === 'waiting' ? (
            <span {...stylex.props(styles.state, styles.stateWaiting)}>
              <span {...stylex.props(styles.dot, styles.dotWaiting)} />
              Waiting for you
            </span>
          ) : (
            createdAt && <TimeAgo iso={createdAt} />
          )}
        </span>
      </div>
    </header>
  );
}

/**
 * The title, renamed in place: click it, type, Enter (or click away) saves and
 * Escape puts it back. An empty or unchanged title is not a rename.
 */
function EditableTitle({
  title,
  onRename,
}: {
  title: string | null;
  onRename: (title: string) => Promise<void>;
}) {
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState('');
  const inputRef = useRef<HTMLInputElement | null>(null);
  // Enter saves and then the input unmounts, which blurs it — with a handler
  // from the same render, so state can't tell the second call to stand down.
  const openRef = useRef(false);

  useEffect(() => {
    if (editing) inputRef.current?.select();
  }, [editing]);

  function start() {
    openRef.current = true;
    setDraft(title ?? '');
    setEditing(true);
  }

  function finish(save: boolean) {
    if (!openRef.current) return;
    openRef.current = false;
    setEditing(false);
    const next = draft.trim();
    if (save && next && next !== title) void onRename(next);
  }

  if (editing) {
    return (
      <h1 {...stylex.props(styles.title)}>
        <input
          ref={inputRef}
          {...stylex.props(styles.titleInput)}
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          onBlur={() => finish(true)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') finish(true);
            else if (e.key === 'Escape') finish(false);
          }}
          aria-label="Conversation title"
          maxLength={200}
        />
      </h1>
    );
  }

  return (
    <h1 {...stylex.props(styles.title, !title && styles.titleEmpty)}>
      <button
        type="button"
        {...stylex.props(styles.titleButton)}
        onClick={start}
        title={title ? `${title} — click to rename` : 'Click to name this conversation'}
      >
        {title ?? 'New conversation'}
      </button>
    </h1>
  );
}

const styles = stylex.create({
  bar: {
    flexShrink: 0,
    paddingBlock: 10,
    // The thread scroller's own gutter, so the column below lines up exactly.
    paddingInline: {default: 20, '@media (max-width: 768px)': 14},
    backgroundColor: colors.bg,
    borderBlockEndWidth: 1,
    borderBlockEndStyle: 'solid',
    borderBlockEndColor: colors.border,
  },
  /**
   * The run spine is fixed to the right edge, full height, so the bar reserves
   * its width the same way the thread and footer do — breakpoints included.
   */
  withSpine: {
    paddingInlineEnd: {
      default: `calc(${layout.spineW} + ${space.s5})`,
      '@media (max-width: 1100px)': space.s5,
      '@media (max-width: 768px)': 14,
    },
  },
  withPanel: {
    paddingInlineEnd: {
      default: `calc(${layout.rightW} + ${space.s5})`,
      '@media (max-width: 1100px)': space.s5,
      '@media (max-width: 768px)': 14,
    },
  },
  column: {
    display: 'flex',
    alignItems: 'center',
    gap: space.s2,
    minWidth: 0,
    minHeight: 24,
  },
  project: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 6,
    flexShrink: 1,
    minWidth: 0,
    maxWidth: '40%',
    fontSize: type.tUi,
    color: {default: colors.textDim, ':hover': colors.text},
    textDecoration: 'none',
    transition: 'color 0.15s ease',
  },
  projectName: {overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap'},
  sep: {color: colors.textFaint, fontSize: type.tUi, flexShrink: 0},
  title: {
    flex: 1,
    minWidth: 0,
    margin: 0,
    fontSize: type.tUi,
    fontWeight: 600,
    lineHeight: 1.4,
    color: colors.text,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  titleEmpty: {color: colors.textDim, fontWeight: 500},
  /**
   * Reads as the title until pointed at. The negative inset lets the hover
   * wash extend past the text without moving it off the column edge.
   */
  titleButton: {
    display: 'block',
    maxWidth: '100%',
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    marginInline: -6,
    paddingBlock: 2,
    paddingInline: 6,
    borderStyle: 'none',
    borderRadius: radii.sm,
    backgroundColor: {default: 'transparent', ':hover': colors.surface2},
    color: 'inherit',
    fontFamily: 'inherit',
    fontSize: 'inherit',
    fontWeight: 'inherit',
    lineHeight: 'inherit',
    textAlign: 'start',
    cursor: 'text',
    transition: 'background-color 0.15s ease',
  },
  /** The same box as the button, so swapping one for the other moves nothing. */
  titleInput: {
    display: 'block',
    width: 'calc(100% + 12px)',
    marginInline: -6,
    paddingBlock: 1,
    paddingInline: 5,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    borderRadius: radii.sm,
    backgroundColor: colors.surface,
    color: colors.text,
    fontFamily: 'inherit',
    fontSize: 'inherit',
    fontWeight: 'inherit',
    lineHeight: 'inherit',
    outline: 'none',
  },
  meta: {
    flexShrink: 0,
    fontSize: type.tSmall,
    color: colors.textFaint,
    fontVariantNumeric: 'tabular-nums',
  },
  state: {display: 'inline-flex', alignItems: 'center', gap: 6},
  stateLive: {color: colors.signalLive},
  stateWaiting: {color: colors.warn},
  dot: {width: 6, height: 6, borderRadius: '50%', flexShrink: 0},
  dotLive: {
    backgroundColor: colors.signalLive,
    animationName: kf.pulse,
    animationDuration: '2.4s',
    animationIterationCount: 'infinite',
  },
  dotWaiting: {backgroundColor: colors.warn},
});
