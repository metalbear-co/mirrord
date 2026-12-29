import './versions.js';
import './page.js';

if (document.querySelector('.mb-since')) import('./notes.js');
// The diagram script loads only on pages that have one.
if (document.querySelector('.mb-stage')) import('./stage.js');
if (document.querySelector('.mb-release-tools, .mb-news-filter')) import('./releases.js');
