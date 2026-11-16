import { defineWidget } from '../types';
import { Tile } from './Tile';
import type { ClaudeUsage } from './types';

export default defineWidget<ClaudeUsage>({
  id: 'claude-usage',
  name: 'Claude Plan Usage',
  group: 'Developer',
  event: 'widget:claude-usage',
  Tile,
});
