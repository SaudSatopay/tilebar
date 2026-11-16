import { defineWidget } from '../types';
import { Tile } from './Tile';
import type { AudioState } from './types';

export default defineWidget<AudioState>({
  id: 'audio-output',
  name: 'Audio Output',
  group: 'System',
  event: 'widget:audio-output',
  Tile,
});
