import { defineWidget } from '../types';
import { Tile } from './Tile';
import type { RadiosState } from './types';

export default defineWidget<RadiosState>({
  id: 'quick-toggles',
  name: 'Quick Toggles',
  group: 'System',
  event: 'widget:quick-toggles',
  Tile,
});
