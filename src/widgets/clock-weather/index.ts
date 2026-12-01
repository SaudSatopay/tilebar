import { defineWidget } from '../types';
import { Tile } from './Tile';
import type { WeatherState } from './types';

export default defineWidget<WeatherState>({
  id: 'clock-weather',
  name: 'Date, Time & Weather',
  description: 'The date, the time and the weather where you are',
  group: 'Time',
  event: 'widget:weather',
  Tile,
});
