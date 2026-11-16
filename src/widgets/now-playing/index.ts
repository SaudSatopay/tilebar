import { defineWidget } from '../types';
import { Tile } from './Tile';
import type { MediaState } from './types';

export default defineWidget<MediaState>({
  id: 'now-playing',
  name: 'Now Playing',
  group: 'Media',
  event: 'widget:now-playing',
  Tile,
});
