// The Korean dictionary, by area of the mod. The key is the English text; see i18n.js.

import { KO_CORE } from "./ko.core.js";
import { KO_SHELL } from "./ko.shell.js";
import { KO_CHAT } from "./ko.chat.js";
import { KO_PAGES } from "./ko.pages.js";
import { KO_ADMIN } from "./ko.admin.js";

export const KO = { ...KO_CORE, ...KO_SHELL, ...KO_CHAT, ...KO_PAGES, ...KO_ADMIN };
