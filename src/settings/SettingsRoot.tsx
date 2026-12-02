import { useCallback, useEffect, useId, useRef, useState } from 'react';
import { APP_NAME } from '../lib/app';
import type { City } from '../lib/bindings/City';
import type { DockEdge } from '../lib/bindings/DockEdge';
import type { DockShape } from '../lib/bindings/DockShape';
import type { DockSize } from '../lib/bindings/DockSize';
import type { DockStyle } from '../lib/bindings/DockStyle';
import type { SettingsPatch } from '../lib/bindings/SettingsPatch';
import type { SettingsView } from '../lib/bindings/SettingsView';
import type { TaskbarMode } from '../lib/bindings/TaskbarMode';
import type { TempUnit } from '../lib/bindings/TempUnit';
import { cmd } from '../lib/ipc';
import s from './Settings.module.css';

const SEARCH_DELAY_MS = 300;

const MODES: ReadonlyArray<{ value: TaskbarMode; label: string }> = [
  { value: 'hide_completely', label: 'Hide completely' },
  { value: 'auto_hide', label: 'Auto-hide' },
];
const UNITS: ReadonlyArray<{ value: TempUnit; label: string }> = [
  { value: 'c', label: '°C' },
  { value: 'f', label: '°F' },
];

type Options<T> = ReadonlyArray<{ value: T; label: string }>;

const EDGES: Options<DockEdge> = [
  { value: 'bottom', label: 'Bottom' },
  { value: 'top', label: 'Top' },
];
const SIZES: Options<DockSize> = [
  { value: 's', label: 'Small' },
  { value: 'm', label: 'Medium' },
  { value: 'l', label: 'Large' },
];
const SHAPES: Options<DockShape> = [
  { value: 'pill', label: 'Pill' },
  { value: 'full_width', label: 'Full width' },
];
const STYLES: Options<DockStyle> = [
  { value: 'glass', label: 'Glass' },
  { value: 'solid_black', label: 'Solid black' },
  { value: 'solid_white', label: 'Solid white' },
];
/** `null` follows Windows' short-time format. */
const CLOCKS: Options<boolean | null> = [
  { value: null, label: 'System' },
  { value: false, label: '12-hour' },
  { value: true, label: '24-hour' },
];

export function SettingsRoot() {
  const [view, setView] = useState<SettingsView | null>(null);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(() => {
    cmd.getSettings().then(setView, (e) => setError(String(e)));
  }, []);
  useEffect(load, [load]);

  const update = useCallback(
    (patch: SettingsPatch) => {
      setError(null);
      cmd.updateSettings(patch).then(setView, (e) => {
        setError(String(e));
        load(); // the view may not have changed; show what is really applied
      });
    },
    [load],
  );

  if (!view) return <main className={s.page}>{error && <p role="alert" className={s.error}>{error}</p>}</main>;

  return (
    <main className={s.page}>
      <h1 className={s.title}>{APP_NAME} settings</h1>
      {error && (
        <p role="alert" className={s.error}>
          {error}
        </p>
      )}

      <fieldset className={s.group}>
        <legend>Windows taskbar</legend>
        {MODES.map((m) => (
          <label key={m.value} className={s.row}>
            <input
              type="radio"
              name="taskbar_mode"
              checked={view.taskbar_mode === m.value}
              onChange={() => update({ taskbar_mode: m.value })}
            />
            {m.label}
          </label>
        ))}
      </fieldset>

      <section className={s.group}>
        <h2 className={s.legend}>Dock</h2>
        <Choice label="Position" options={EDGES} value={view.edge} onPick={(edge) => update({ edge })} />
        <Choice label="Size" options={SIZES} value={view.size} onPick={(size) => update({ size })} />
        <Choice label="Shape" options={SHAPES} value={view.shape} onPick={(shape) => update({ shape })} />
        <Choice label="Style" options={STYLES} value={view.style} onPick={(style) => update({ style })} />
        <Choice label="Clock" options={CLOCKS} value={view.clock_24h} onPick={(clock_24h) => update({ clock_24h })} />
      </section>

      <section className={s.group}>
        <h2 className={s.legend}>Weather</h2>
        <CityPicker current={view.city} onPick={(city) => update({ city })} />
        <fieldset className={s.inline}>
          <legend className={s.visuallyHidden}>Temperature unit</legend>
          {UNITS.map((u) => (
            <label key={u.value} className={s.row}>
              <input
                type="radio"
                name="unit"
                checked={view.unit === u.value}
                onChange={() => update({ unit: u.value })}
              />
              {u.label}
            </label>
          ))}
        </fieldset>
      </section>

      <section className={s.group}>
        <h2 className={s.legend}>Options</h2>
        <Switch label="Window previews" on={view.previews} onToggle={(previews) => update({ previews })} />
        {/* Off and disabled until the D3 gate passes (Rust's minanim::GATE_GO); Rust ignores it too. */}
        <Switch
          label="Minimize animation"
          on={view.minimize_animation_available && view.minimize_animation}
          unavailable={view.minimize_animation_available ? undefined : 'Not available yet'}
          onToggle={(minimize_animation) => update({ minimize_animation })}
        />
        <Switch
          label="Renew Claude sign-in"
          on={view.claude_auto_renew}
          onToggle={(claude_auto_renew) => update({ claude_auto_renew })}
        />
        <Switch
          label="Show dock in screenshots"
          on={view.glass_in_screenshots}
          onToggle={(glass_in_screenshots) => update({ glass_in_screenshots })}
        />
        <Switch label="Launch at login" on={view.launch_at_login} onToggle={(launch_at_login) => update({ launch_at_login })} />
      </section>

      <button
        type="button"
        className={s.quit}
        onClick={() => cmd.quitAndRestore().catch((e) => setError(String(e)))}
      >
        Restore taskbar &amp; quit
      </button>
    </main>
  );
}

/** A labelled row of radio buttons; picking the checked one sends nothing. */
function Choice<T extends string | boolean | null>({
  label,
  options,
  value,
  onPick,
}: {
  label: string;
  options: Options<T>;
  value: T;
  onPick: (value: T) => void;
}) {
  const id = useId();
  return (
    <div className={s.choice}>
      <span id={id} className={s.choiceLabel}>
        {label}
      </span>
      <div role="radiogroup" aria-labelledby={id} className={s.options}>
        {options.map((o) => (
          <label key={String(o.value)} className={s.row}>
            <input type="radio" name={id} checked={value === o.value} onChange={() => onPick(o.value)} />
            {o.label}
          </label>
        ))}
      </div>
    </div>
  );
}

/** A checkbox row. With `unavailable` (why) it is disabled and shows the reason after its label,
 *  outside it, so the reason is the checkbox's description, not part of its name. */
function Switch({
  label,
  on,
  onToggle,
  unavailable,
}: {
  label: string;
  on: boolean;
  onToggle: (on: boolean) => void;
  unavailable?: string;
}) {
  const noteId = useId();
  const row = (
    <label className={s.row}>
      <input
        type="checkbox"
        checked={on}
        disabled={unavailable !== undefined}
        aria-describedby={unavailable === undefined ? undefined : noteId}
        onChange={(e) => {
          if (unavailable === undefined) onToggle(e.target.checked);
        }}
      />
      {label}
    </label>
  );
  if (unavailable === undefined) return row;
  return (
    <div className={s.row}>
      {row}
      <span id={noteId} className={s.note}>
        {unavailable}
      </span>
    </div>
  );
}

function CityPicker({ current, onPick }: { current: City | null; onPick: (city: City) => void }) {
  const [query, setQuery] = useState('');
  const [results, setResults] = useState<City[]>([]);
  const latest = useRef('');

  useEffect(() => {
    latest.current = query;
    if (!query.trim()) {
      setResults([]);
      return;
    }
    const timer = setTimeout(() => {
      cmd.searchCity(query).then(
        (found) => {
          if (latest.current === query) setResults(found); // drop answers to older keystrokes
        },
        () => setResults([]),
      );
    }, SEARCH_DELAY_MS);
    return () => clearTimeout(timer);
  }, [query]);

  return (
    <div className={s.city}>
      <div className={s.current}>{current ? current.name : 'No city set'}</div>
      <input
        type="search"
        aria-label="City"
        placeholder="Search for a city"
        className={s.input}
        value={query}
        onChange={(e) => setQuery(e.target.value)}
      />
      {results.length > 0 && (
        <ul className={s.results}>
          {results.map((c) => (
            <li key={`${c.lat},${c.lon}`}>
              <button
                type="button"
                className={s.result}
                onClick={() => {
                  onPick(c);
                  setQuery('');
                }}
              >
                {c.name}
              </button>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
