import { appName } from './generated/metadata';
import { translations } from './generated/translations';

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

export function translate(locale: string, text: string, savedLanguage: string): string {
  const selected = savedLanguage.toLowerCase();
  const table = translations[languageFor(selected && selected !== 'default' ? selected : locale)];
  const placeholder = /\{(.*?)\}/.exec(text);
  const key = text.replace(/\{.*?\}/, '{}');
  const value = (table && Object.hasOwn(table, key) && table[key]) ||
    (Object.hasOwn(translations.en, key) && translations.en[key]) || key;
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
