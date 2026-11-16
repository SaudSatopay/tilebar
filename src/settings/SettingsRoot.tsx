import { useCallback, useEffect, useRef, useState } from 'react';
import { APP_NAME } from '../lib/app';
import type { City } from '../lib/bindings/City';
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

      <label className={s.row}>
        <input
          type="checkbox"
          checked={view.launch_at_login}
          onChange={(e) => update({ launch_at_login: e.target.checked })}
        />
        Launch at login
      </label>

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
