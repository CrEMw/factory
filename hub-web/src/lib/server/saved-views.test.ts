import assert from 'node:assert/strict';
import { test } from 'node:test';
import { namedCircles, removeProgram, saveProgram } from './saved-views.ts';

test('a saved view keeps the filters only, and its text cannot leave the literal', () => {
  const search = '?view=list&q=a%22b&offset=100&month=2027-01&new=4r&foo=1';
  assert.equal(saveProgram(' Mine ', search, ''), 'hub_view("Mine", "view=list&q=a%22b").');
  assert.equal(saveProgram('x"). retract p("\\', '', 'home'), 'hub_view("x\\"). retract p(\\"\\\\", "")@"home".');
  assert.equal(removeProgram({ name: 'a\nb', query: '', circle: '' }), 'retract hub_view("a\\nb", "").');
  assert.equal(saveProgram(' ', '', ''), null);
  assert.equal(saveProgram('x'.repeat(61), '', ''), null);
});

test('a circle with a name and a key is offered once, by its name', () => {
  const rows = [['017', 'AI Team'], ['017', 'ai-team'], ['018', 'ops'], ['018', 'Équipe'], ['home', 'home']];
  const named = namedCircles(rows).map(({ id, name }) => `${id} ${name}`);
  assert.deepEqual(named.sort(), ['017 AI Team', '018 Équipe', 'home home']);
});
