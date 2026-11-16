import { defineWidget } from '../types';
import { Tile } from './Tile';
import type { WeatherState } from './types';

export default defineWidget<WeatherState>({
  id: 'clock-weather',
  name: 'Date, Time & Weather',
  group: 'Time',
  event: 'widget:weather',
  Tile,
});
