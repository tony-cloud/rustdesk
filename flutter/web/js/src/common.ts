import { appName } from './generated/metadata';
import { english, localeFiles } from './generated/translations';

const languageAliases = new Map([
  ['kk', 'kz'], ['ka', 'ge'], ['iw', 'he'], ['in', 'id'], ['no', 'nb'], ['nn', 'nb'], ['br', 'pt-br'],
]);

// Locale aliases match src/lang.rs. Portuguese and Chinese use regional tables.
function languageFor(locale: string): string {
  const [language, ...variants] = locale.toLowerCase().split(/[-_]/);
  if (language === 'zh') {
    const traditional = variants.includes('tw') ||
      (!variants.includes('hans') && variants.some((part) => ['hk', 'mo', 'hant'].includes(part)));
    return traditional ? 'zh-tw' : 'zh-cn';
  }
  if (language === 'pt') return variants.length === 0 || variants[0] === 'br' ? 'pt-br' : 'pt-pt';
  return languageAliases.get(language) ?? language;
}

export function createTranslator(browser: Window) {
  const tables = new Map<string, Record<string, string>>();

  function selectedLanguage(saved: string, locale?: string) {
    return languageFor(saved && saved.toLowerCase() !== 'default' ? saved : locale || browser.navigator.language || 'en');
  }

  async function prepare(savedLanguage: string): Promise<void> {
    const code = selectedLanguage(savedLanguage);
    if (!Object.hasOwn(localeFiles, code) || tables.has(code)) return;
    const request = new AbortController();
    const timeout = setTimeout(() => request.abort(), 4000);
    try {
      const url = new URL(`js/dist/locales/${localeFiles[code]}`, browser.document.baseURI);
      if (url.origin !== browser.location.origin) return;
      const response = await browser.fetch(url, {
        credentials: 'omit', mode: 'same-origin', redirect: 'error', signal: request.signal,
      });
      if (!response.ok) return;
      const table = await response.json();
      if (table && typeof table === 'object' && !Array.isArray(table) &&
        Object.values(table).every((value) => typeof value === 'string')) {
        tables.set(code, table);
      }
    } catch {
      // Keep English available offline and retry the next time this language is selected.
    } finally {
      clearTimeout(timeout);
    }
  }

  function translate(locale: string, text: string, savedLanguage: string): string {
    if (text === '__startup_font') return text;
    return translateText(text, tables.get(selectedLanguage(savedLanguage, locale)));
  }

  function startupFont(savedLanguage: string): string {
    return tables.get(selectedLanguage(savedLanguage))?.__startup_font ?? '';
  }

  return { prepare, translate, startupFont };
}

function translateText(text: string, table?: Record<string, string>): string {
  const placeholder = /\{(.*?)\}/.exec(text);
  const key = text.replace(/\{.*?\}/, '{}');
  const value = (table && Object.hasOwn(table, key) && table[key]) ||
    (Object.hasOwn(english, key) && english[key]) || key;
  const branded = key.startsWith('upgrade_rustdesk_server_pro') || key === 'powered_by_me'
    ? value : value.replaceAll('RustDesk', appName);
  return placeholder ? branded.replaceAll('{}', () => placeholder[1]) : branded;
}

export function versionNumber(version: string): number {
  const parsePart = (part: string) => /^\+?\d+$/.test(part) ? Number(part) : 0;
  const [release, revision = ''] = version.split('-');
  const parts = release.split('.').map(parsePart);
  const patch = parts.pop() ?? 0;
  const base = parts.reduce((acc, part) => acc * 1000 + part, 0);
  return base * 1000 + patch * 10 + parsePart(revision);
}

export function stringResult(value: unknown): string {
  if (typeof value === 'string') return value;
  return value == null ? '' : JSON.stringify(value, stringifyBigInt);
}

export function stringifyBigInt(_key: string, value: unknown): unknown {
  return typeof value === 'bigint' ? value.toString() : value;
}
