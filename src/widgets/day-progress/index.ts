import { defineWidget } from '../types';
import { Tile } from './Tile';

export default defineWidget<undefined>({
  id: 'day-progress',
  name: 'Day Progress',
  description: 'How much of today has passed',
  group: 'Time',
  event: '',
  Tile,
});
