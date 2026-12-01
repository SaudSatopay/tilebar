import { defineWidget } from '../types';
import { Tile } from './Tile';
import type { BatteryState } from './types';

export default defineWidget<BatteryState>({
  id: 'battery',
  name: 'Battery',
  description: 'Battery level and charging state',
  group: 'System',
  event: 'widget:battery',
  Tile,
});
