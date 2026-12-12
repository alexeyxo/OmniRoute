import { createTranslator, type AbstractIntlMessages } from "use-intl";
let current: { locale: string; messages: AbstractIntlMessages };
export function setMessages(locale: string, messages: AbstractIntlMessages) {
  current = { locale, messages };
}
export async function getTranslations(namespace: string) {
  return createTranslator({ ...current, namespace });
}
