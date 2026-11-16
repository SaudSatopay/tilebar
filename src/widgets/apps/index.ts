import { defineWidget } from '../types';
import { Tile } from './Tile';
import type { AppsState } from './types';

export default defineWidget<AppsState>({
  id: 'apps',
  name: 'Apps',
  group: 'Apps',
  event: 'widget:apps',
  Tile,
});
