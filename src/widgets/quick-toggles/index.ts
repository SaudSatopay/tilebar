import { defineWidget } from '../types';
import { Tile } from './Tile';
import type { RadiosState } from './types';

export default defineWidget<RadiosState>({
  id: 'quick-toggles',
  name: 'Quick Toggles',
  description: 'Wi-Fi and Bluetooth on or off',
  group: 'System',
  event: 'widget:quick-toggles',
  Tile,
});
