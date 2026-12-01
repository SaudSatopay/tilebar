import { defineWidget } from '../types';
import { Tile } from './Tile';
import type { AudioState } from './types';

export default defineWidget<AudioState>({
  id: 'audio-output',
  name: 'Audio Output',
  description: 'Volume and mute for the speakers or headphones in use',
  group: 'System',
  event: 'widget:audio-output',
  Tile,
});
