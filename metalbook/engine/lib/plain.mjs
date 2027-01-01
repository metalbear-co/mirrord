// The plain Markdown copy of a page, for AI tools and the "Copy page" button.
import { hiding, INLINE_CODE, outsideFences } from './markdown.mjs';

export function plainPage(page, absolute) {
  const body = outsideFences(page.body, (run) =>
    hiding(INLINE_CODE, run, (text) =>
      text
        .replace(/\{% hint style="(\w+)" %\}/g, (_, style) => `**${{ warning: 'Warning', danger: 'Danger', success: 'Tip' }[style] ?? 'Note'}:**`)
        .replace(/\{% tab title="([^"]*)" %\}/g, '**$1**')
        .replace(/\{% (?:embed|content-ref) url="([^"]*)" %\}/g, '$1')
        .replace(/^[ \t]*\{% [^%]*%\}[ \t]*\n?/gm, '')
        .replace(/\s*\{#[^}\s]+\}[ \t]*$/gm, '')
        .replace(/!\[((?:\\.|[^\]\\])*)\]\((?:<[^>]+>|[^\s)]+)(?:\s+"[^"]*")?\)/g, (_, alt) => (alt ? `(Image: ${alt})` : ''))
        .replace(/(\]\()(?:<([^>]+)>|([^\s)]+))/g, (_, open, one, two) => open + (/^[a-z][\w+.-]*:/i.test(one ?? two) ? (one ?? two) : absolute(one ?? two))),
    ),
  );
  return `# ${page.title}\n\n${body.replace(/\n{3,}/g, '\n\n').trim()}\n`;
}
