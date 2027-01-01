// Gives each page the neighbours from its own tab, in sidebar order.
import { defineRouteMiddleware } from '@astrojs/starlight/route-data';
import nav from './generated/nav.json';
import { address, flatten } from './nav';

const order = new Map(nav.map((section) => [section.id, section.groups.flatMap((group) => flatten(group.items)).filter((item) => !item.external)]));

export const onRequest = defineRouteMiddleware((context) => {
  const route = context.locals.starlightRoute;
  const mb = route.entry.data.mb;
  if (!mb) return;
  const list = order.get(mb.section) ?? [];
  const index = list.findIndex((item) => item.path === mb.path);
  const link = (item) => item && { type: 'link', label: item.label, href: address(item.path), isCurrent: false, badge: undefined, attrs: {} };
  route.pagination = { prev: link(list[index - 1]), next: link(list[index + 1]) };
});
