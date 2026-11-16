import { defineWidget } from '../types';
import { Tile } from './Tile';
import type { ScreenTimeToday } from './types';

export default defineWidget<ScreenTimeToday>({
  id: 'screen-time',
  name: 'Screen Time',
  group: 'Productivity',
  event: 'widget:screen-time',
  Tile,
});
