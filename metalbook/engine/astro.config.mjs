import { defineConfig } from 'astro/config';
import { satteri } from '@astrojs/markdown-satteri';
import starlight from '@astrojs/starlight';
import { DIST, SITE, site } from './lib/site.mjs';

const part = (name) => `./src/components/${name}.astro`;

export default defineConfig({
  site: site.url,
  base: site.base,
  trailingSlash: 'never',
  outDir: DIST,
  build: { format: 'file', inlineStylesheets: 'never' },
  devToolbar: { enabled: false },
  markdown: { processor: satteri({ features: { headingAttributes: true, smartPunctuation: false } }) },
  integrations: [
    starlight({
      title: site.name,
      pagefind: true,
      favicon: '/favicon.svg',
      lastUpdated: true,
      customCss: ['./src/generated/diagrams.css', './src/styles/metalbook.css', `${SITE}/theme/fonts.css`, `${SITE}/theme/theme.css`],
      routeMiddleware: './src/route.ts',
      expressiveCode: {
        themes: ['github-dark-dimmed', 'github-light'],
        styleOverrides: { borderRadius: '0.6rem', codeFontFamily: 'var(--sl-font-mono)', codeFontSize: '0.84rem' },
      },
      components: Object.fromEntries(['Header', 'Sidebar', 'PageTitle', 'Head', 'SiteTitle', 'Footer', 'Search', 'TableOfContents'].map((name) => [name, part(name)])),
    }),
  ],
});
