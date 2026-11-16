import {
  useEffect,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent,
  type PointerEvent,
  type WheelEvent,
} from 'react';
import { Volume, Volume1, Volume2, VolumeX } from 'lucide-react';
import { cmd } from '../../lib/ipc';
import t from '../tile.module.css';
import s from './Tile.module.css';
import type { AudioState } from './types';
import { wheelSteps, wheelUnits } from './wheel';

/** One wheel step (a mouse notch, or 100 units of touchpad scrolling) and arrow keys: ±2% (spec §2). */
const STEP = 0.02;
/** PageUp / PageDown. */
const PAGE_STEP = 0.1;
/** Slider geometry, mirroring `--knob` and `--inset-x` in Tile.module.css. */
const KNOB = 15;
const INSET_X = 1;

const clamp01 = (v: number) => Math.min(1, Math.max(0, v));
const warn = (name: string) => (err: unknown) => console.warn(`${name} failed`, err);

/** The level whose knob centre sits under `clientX`, or null if the track has no width. */
function levelAt(clientX: number, rect: DOMRect): number | null {
  const travel = rect.width - KNOB - 2 * INSET_X;
  if (!(travel > 0)) return null;
  return clamp01((clientX - rect.left - INSET_X - KNOB / 2) / travel);
}

function speakerIcon(volume: number, muted: boolean) {
  if (muted || volume <= 0) return VolumeX;
  if (volume < 0.34) return Volume;
  if (volume < 0.67) return Volume1;
  return Volume2;
}

export function Tile({ data }: { data: AudioState | undefined }) {
  if (!data) {
    return (
      <div className={`${t.tile} ${s.audio}`} data-state="placeholder">
        <div className={s.top}>
          <span className={s.icon}>
            <Volume size={10} strokeWidth={2.4} />
          </span>
          <span className={s.name}>Audio</span>
        </div>
        <div className={s.track} />
      </div>
    );
  }
  return <LiveAudio data={data} />;
}

/** `set_volume` for the latest level, sent at most once per animation frame. */
function useFrameThrottledSetVolume() {
  const pending = useRef<number | null>(null);
  const frame = useRef(0);
  useEffect(
    () => () => {
      cancelAnimationFrame(frame.current);
      frame.current = 0;
    },
    [],
  );
  return (level: number) => {
    pending.current = level;
    if (frame.current) return;
    frame.current = requestAnimationFrame(() => {
      frame.current = 0;
      const next = pending.current;
      pending.current = null;
      if (next !== null) cmd.setVolume(next).catch(warn('set_volume'));
    });
  };
}

function LiveAudio({ data }: { data: AudioState }) {
  // While dragging, the knob follows the pointer instead of the (slightly later) echo from Rust.
  const [dragLevel, setDragLevel] = useState<number | null>(null);
  const dragging = useRef(false);
  const wheelAcc = useRef(0);
  const setVolumeThrottled = useFrameThrottledSetVolume();

  // Once the drag is over, the next report from Rust takes over again.
  useEffect(() => {
    if (!dragging.current) setDragLevel(null);
  }, [data.volume, data.muted, data.device_name]);

  const level = dragLevel ?? clamp01(data.volume);
  const pct = Math.round(level * 100);
  const Icon = speakerIcon(level, data.muted);

  const dragTo = (e: PointerEvent<HTMLDivElement>) => {
    const next = levelAt(e.clientX, e.currentTarget.getBoundingClientRect());
    if (next === null) return;
    setDragLevel(next);
    setVolumeThrottled(next);
  };
  const onPointerDown = (e: PointerEvent<HTMLDivElement>) => {
    if (e.button !== 0) return;
    dragging.current = true;
    // jsdom has no pointer capture; in WebView2 it keeps the drag alive outside the track.
    e.currentTarget.setPointerCapture?.(e.pointerId);
    dragTo(e);
  };
  const onPointerMove = (e: PointerEvent<HTMLDivElement>) => {
    if (dragging.current) dragTo(e);
  };
  const endDrag = () => {
    dragging.current = false;
  };

  const nudge = (delta: number) => cmd.nudgeVolume(delta).catch(warn('nudge_volume'));
  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    switch (e.key) {
      case 'ArrowRight':
      case 'ArrowUp':
        nudge(STEP);
        break;
      case 'ArrowLeft':
      case 'ArrowDown':
        nudge(-STEP);
        break;
      case 'PageUp':
        nudge(PAGE_STEP);
        break;
      case 'PageDown':
        nudge(-PAGE_STEP);
        break;
      case 'Home':
        cmd.setVolume(0).catch(warn('set_volume'));
        break;
      case 'End':
        cmd.setVolume(1).catch(warn('set_volume'));
        break;
      default:
        return;
    }
    e.preventDefault();
  };
  const onWheel = (e: WheelEvent<HTMLDivElement>) => {
    const { wheelDeltaY } = e.nativeEvent as globalThis.WheelEvent & { wheelDeltaY?: number };
    const { acc, steps } = wheelSteps(wheelAcc.current, wheelUnits(e.deltaY, wheelDeltaY));
    wheelAcc.current = acc;
    // Scrolling up (negative deltaY) turns the volume up.
    if (steps !== 0) nudge(-steps * STEP);
  };

  return (
    <div className={`${t.tile} ${s.audio} ${data.muted ? s.muted : ''}`} onWheel={onWheel}>
      <div className={s.top}>
        <button
          type="button"
          className={`${t.bare} ${s.icon}`}
          aria-label="Mute"
          aria-pressed={data.muted}
          onClick={() => cmd.toggleMute().catch(warn('toggle_mute'))}
        >
          <Icon size={10} strokeWidth={2.4} role="img" aria-label={data.muted ? 'Muted' : 'Volume'} />
        </button>
        <span className={s.name} title={data.device_name}>
          {data.device_name}
        </span>
        <span className={s.pct}>{pct}%</span>
      </div>
      <div
        className={s.track}
        role="slider"
        tabIndex={0}
        aria-label="Volume"
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={pct}
        aria-valuetext={data.muted ? `${pct}%, muted` : `${pct}%`}
        style={{ '--level': level } as CSSProperties}
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={endDrag}
        onPointerCancel={endDrag}
        onLostPointerCapture={endDrag}
        onKeyDown={onKeyDown}
      >
        <span className={s.fill} />
        <span className={s.knob} />
      </div>
    </div>
  );
}
