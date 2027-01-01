// Heading anchors follow GitBook's rule, so every existing #link keeps working.
const MAX = 100;

export function slugify(text) {
  let slug = text
    .toLowerCase()
    .replace(/['’]/g, '')
    .replace(/</g, '-less-than-')
    .replace(/>(?=\w)/g, '-greater-than-')
    .replace(/>/g, '-greater-than')
    .replace(/&/g, '-and-')
    .replace(/ \+ /g, '\n')
    .split('\n')
    .map((part) => part.replace(/[^\p{L}\p{N}._-]+/gu, '-').replace(/-{2,}/g, '-').replace(/^[-.]+|[-.]+$/g, ''))
    .filter(Boolean)
    .join('--');
  if (/^[0-9]/.test(slug)) slug = `id-${slug}`;
  return slug.slice(0, MAX).replace(/^-+|-+$/g, '');
}

// Repeated headings on one page become name, name-1, name-2. A heading can bring its own anchor.
export function slugger() {
  const seen = new Map();
  return (text, own) => {
    const base = own ?? slugify(text);
    const count = seen.get(base) ?? 0;
    seen.set(base, count + 1);
    return count ? `${base}-${count}` : base;
  };
}

// A page address part, as GitBook builds it from a sidebar group title.
export const pathPart = (text) => text.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '');
