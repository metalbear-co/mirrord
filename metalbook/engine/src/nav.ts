export interface Item {
  label: string;
  path?: string;
  href?: string;
  external?: boolean;
  isNew?: boolean;
  items: Item[];
}
const base = import.meta.env.BASE_URL.replace(/\/$/, '');
export const address = (path = '') => base + path || '/';
export const flatten = (items: Item[]): Item[] => items.flatMap((item) => [item, ...flatten(item.items)]);
export const holds = (item: Item, path: string): boolean => item.path === path || item.items.some((child) => holds(child, path));
