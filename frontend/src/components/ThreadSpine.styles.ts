import * as stylex from '@stylexjs/stylex';

import {kf} from '../theme/keyframes.stylex';
import {bp, channels, colors, layout, radii, space, type} from '../theme/tokens.stylex';

/* ── Styles for ThreadSpine.tsx ────────────────────────────────────────
   A thin fixed strip on the right edge holding one short horizontal tick per
   turn, and the tiny popup a tick shows on hover. No column, no footer: the
   strip is `layout.spineW` wide whether or not a run is live. */

export const rail = stylex.create({
  root: {
    position: 'fixed',
    insetBlock: 0,
    insetInlineEnd: 0,
    width: layout.spineW,
    display: {default: 'flex', [bp.wide]: 'none'},
    flexDirection: 'column',
    zIndex: 20,
  },
  /** Scrolls when a long thread's ticks outgrow the viewport. */
  track: {
    flex: 1,
    display: 'flex',
    flexDirection: 'column',
    overflowY: 'auto',
    paddingBlock: space.s4,
    scrollbarWidth: 'none',
    '::-webkit-scrollbar': {display: 'none'},
  },
  /** Auto margins centre the ticks when they fit and let them scroll when not. */
  ticks: {
    marginBlock: 'auto',
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'stretch',
  },
  /** Reopens the browser panel, which outlives the turn that opened it. */
  browser: {
    flexShrink: 0,
    display: 'flex',
    justifyContent: 'center',
    paddingBlock: space.s3,
    backgroundColor: 'transparent',
    borderStyle: 'none',
    cursor: 'pointer',
    color: {default: colors.textDim, ':hover': colors.text},
    transition: 'color 0.15s',
  },
});

/** One turn: a short line inside a full-width hit area. */
export const tick = stylex.create({
  hit: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'center',
    width: '100%',
    paddingBlock: 3,
    paddingInline: 0,
    backgroundColor: 'transparent',
    borderStyle: 'none',
    cursor: 'pointer',
    opacity: {default: 0.55, ':hover': 1, ':focus-visible': 1},
    transition: 'opacity 0.15s',
  },
  pending: {cursor: 'default', opacity: 1},
  line: {
    display: 'block',
    width: 12,
    height: 2,
    borderRadius: 1,
    backgroundColor: 'currentColor',
    transition: 'width 0.15s',
  },
  /* Role is carried by the reserved signal hues: the user's turn is the
     accent, the assistant's the tool blue. */
  user: {color: colors.accent},
  assistant: {color: colors.signalTool},
  blocked: {color: colors.warn},
  error: {color: colors.errorText},
  /** The turn filling the reader's viewport: longer, and at full strength. */
  current: {width: 20},
  live: {
    color: colors.signalLive,
    animationName: kf.spinePing,
    animationDuration: '1.4s',
    animationTimingFunction: 'ease-in-out',
    animationIterationCount: 'infinite',
  },
});

/**
 * The hover popup. Fixed rather than nested in the track, which scrolls and
 * would clip it; the component supplies `top` from the tick's own rect.
 */
export const peek = stylex.create({
  card: {
    position: 'fixed',
    insetInlineEnd: `calc(${layout.spineW} + ${space.s1})`,
    transform: 'translateY(-50%)',
    maxWidth: 260,
    paddingBlock: 4,
    paddingInline: space.s2,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.glassBorder,
    borderRadius: radii.sm,
    backgroundColor: colors.glassBg,
    boxShadow: `0 4px 14px rgba(${channels.shadow}, 0.22)`,
    fontSize: type.tMicro,
    lineHeight: 1.4,
    color: colors.text,
    display: '-webkit-box',
    WebkitBoxOrient: 'vertical',
    WebkitLineClamp: 2,
    overflow: 'hidden',
    zIndex: 30,
    pointerEvents: 'none',
    animationName: kf.panelEnter,
    animationDuration: '0.1s',
    animationFillMode: 'both',
  },
});
