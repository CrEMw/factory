/** A string literal of Datalog. A backslash keeps the next character, \n is a new line. */
export const datalogString = (text: string): string => `"${text.replace(/[\\"]/g, '\\$&').replace(/\r\n?|\n/g, '\\n')}"`;
