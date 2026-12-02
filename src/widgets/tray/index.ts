import { defineWidget } from '../types';
import { Tile } from './Tile';

export default defineWidget<undefined>({
  id: 'tray',
  name: 'Tray',
  description: "Your tray icons, in Windows' own panel",
  group: 'System',
  event: '',
  Tile,
});
