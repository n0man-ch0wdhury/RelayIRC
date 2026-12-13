import { expect, test } from './relay.mjs';

test('conversations and members are a tap away', async ({ visitor }) => {
  const alice = await visitor();
  await alice.join('alice');
  const { page } = alice;
  await alice.say('hi from my phone');
  await alice.sees('hi from my phone');
  await expect(page.locator('#sidebar')).toBeHidden();
  await expect(page.locator('#members')).toBeHidden();
  await page.getByRole('button', { name: 'Conversations' }).tap();
  await expect(alice.conversation('#lobby')).toBeInViewport();
  await alice.conversation('RelayIRC').tap();
  await expect(page.locator('#sidebar')).toBeHidden();
  await expect(page.getByRole('heading')).toHaveText('RelayIRC');

  // Nothing is cut off at the side.
  const [content, screen] = await page.evaluate(() => [document.body.scrollWidth, innerWidth]);
  expect(content).toBeLessThanOrEqual(screen);
});
