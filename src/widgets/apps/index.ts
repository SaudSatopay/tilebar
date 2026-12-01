import { defineWidget } from '../types';
import { Tile } from './Tile';
import type { AppsState } from './types';

export default defineWidget<AppsState>({
  id: 'apps',
  name: 'Apps',
  description: 'Start, your pinned apps and the apps that are running',
  group: 'Apps',
  event: 'widget:apps',
  Tile,
});
