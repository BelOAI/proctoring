// Cheerio's selector engine still reads isTag from its domutils adapter.
// Remove this bridge when cheerio-select imports it from domhandler.
export * from "domutils-current";
export { isTag } from "domhandler";
