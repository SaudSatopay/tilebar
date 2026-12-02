import { defineWidget } from '../types';
import { Popover } from './Popover';
import { Tile } from './Tile';
import type { ScreenTimeToday } from './types';

export default defineWidget<ScreenTimeToday>({
  id: 'screen-time',
  name: 'Screen Time',
  description: 'Time spent in each app today',
  group: 'Productivity',
  event: 'widget:screen-time',
  Tile,
  Popover,
});
