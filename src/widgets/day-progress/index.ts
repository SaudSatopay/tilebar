import { defineWidget } from '../types';
import { Tile } from './Tile';

export default defineWidget<undefined>({
  id: 'day-progress',
  name: 'Day Progress',
  group: 'Time',
  event: '',
  Tile,
});
