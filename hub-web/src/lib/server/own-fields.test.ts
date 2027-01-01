import assert from 'node:assert/strict';
import { test } from 'node:test';
import { changeProgram, ownFields, parseValues, shownValues } from '#lib/server/own-fields';

test('a field of tickets is a stored predicate with a ticket and a value', () => {
  const declared = [
    'severity(ticket: hub_node, level: string) one', 'home_cost(ticket: hub_node, eur: number)', 'hub_title(ticket: hub_node, title: string) one',
    'blocks(src: hub_node, dst: hub_node) input', 'seen(ticket: hub_node, by: hub_node)', 'total(ticket: hub_node, n: number)'
  ].map((declaration) => ({ name: '', declaration, rules: declaration.startsWith('total') ? ['total(T, 1) :- x(T).'] : [] }));
  assert.deepEqual(ownFields(declared), [{ name: 'severity', type: 'string', one: true }, { name: 'home_cost', type: 'number', one: false }]);
});

test('values are checked against the type, and only the difference is written', () => {
  const cost = { name: 'cost', type: 'number', one: false } as const;
  assert.deepEqual(parseValues(cost, '5\r\n\r\n 7.5 \n5'), [5, 7.5]);
  assert.equal(parseValues(cost, '5\nx'), undefined);
  assert.equal(parseValues({ ...cost, type: 'boolean', one: true }, 'yes'), undefined);
  assert.deepEqual(parseValues({ ...cost, type: 'string', one: true }, ''), []);
  assert.equal(changeProgram(cost, '4r', 'home', [5, 6], [6, 7]), 'retract cost("4r", 5)@"home".\ncost("4r", 7)@"home".');
  assert.deepEqual(shownValues('["check ","a\\nb",5]'), ['check ', 'a\nb', 5]);
  for (const bad of ['', '{}', '[null]']) assert.equal(shownValues(bad), undefined);
  assert.equal(changeProgram({ ...cost, type: 'string' }, '4r', 'home', [], ['a"b']), 'cost("4r", "a\\"b")@"home".');
});
