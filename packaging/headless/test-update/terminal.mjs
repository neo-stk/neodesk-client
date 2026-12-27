// A person's terminal in the console, for run.py and windows/run.py:
//   node terminal.mjs <node_modules/playwright> <console> <password file> <device> <seconds> [<PowerShell's tick file>]
// Counts in the shell, into /tmp/tick or that file, for that long. BROWSER_CHANNEL
// names an installed browser. Says "lost" when the
// session ended before, and prints what the page shows when no shell opens.
import fs from 'node:fs';
import { pathToFileURL } from 'node:url';
const [playwright, base, file, device, seconds, tick] = process.argv.slice(2);
const { chromium } = await import(pathToFileURL(playwright + '/index.mjs').href);
const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL });
const prompt = tick ? /PS\s[A-Z]:\\/ : /[$#] /;
const count = tick
	? `$i=0; while (1) { sleep 1; $i++; $i | Set-Content ${tick}; $i }`
	: 'i=0; while sleep 1; do i=$((i+1)); echo $i | tee /tmp/tick; done';
const page = await (await browser.newContext({ baseURL: base, ignoreHTTPSErrors: true })).newPage();
const shown = async () => (await page.locator('body').innerText()).replace(/\s+/g, ' ');
try {
	await page.goto('/login?autoLaunch=0');
	await page.locator('input').nth(0).fill('admin');
	await page.locator('input[type=password]').fill(fs.readFileSync(file, 'utf8'));
	await page.getByRole('button', { name: 'Sign in', exact: true }).click();
	await page.waitForURL((u) => !u.pathname.startsWith('/login'));
	await page.goto(`/remote/session/${encodeURIComponent(device)}?session=terminal`);
	const rows = () => page.locator('.xterm-rows').first().innerText().catch(() => '');
	const until = Date.now() + 25_000;
	while (Date.now() < until && !prompt.test(await rows()) && !/being updated/.test(await shown())) await page.waitForTimeout(300);
	if (!prompt.test(await rows())) {
		console.log('no shell:', await shown());
	} else {
		await page.locator('.xterm').first().click();
		await page.keyboard.type(count + '\n');
		const end = Date.now() + Number(seconds) * 1000;
		let last = '', still = 0;
		while (Date.now() < end) {
			await page.waitForTimeout(1000);
			const now = await rows();
			still = now === last ? still + 1 : 0;
			last = now;
			if (still > 6) { console.log('lost:', (await shown()).slice(-300)); break; }
		}
		console.log('closed by the person');
		console.log('shell:', last.slice(-200));
	}
} finally {
	await browser.close();
}
