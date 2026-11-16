import { defineWidget } from '../types';
import { Tile } from './Tile';
import type { BatteryState } from './types';

export default defineWidget<BatteryState>({
  id: 'battery',
  name: 'Battery',
  group: 'System',
  event: 'widget:battery',
  Tile,
});
