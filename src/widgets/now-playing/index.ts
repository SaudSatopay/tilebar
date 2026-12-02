import { defineWidget } from '../types';
import { Popover } from './Popover';
import { Tile } from './Tile';
import type { MediaState } from './types';

export default defineWidget<MediaState>({
  id: 'now-playing',
  name: 'Now Playing',
  description: 'The song or video playing now, with play and skip',
  group: 'Media',
  event: 'widget:now-playing',
  Tile,
  Popover,
});
