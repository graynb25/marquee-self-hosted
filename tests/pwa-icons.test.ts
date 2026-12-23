import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const root = new URL("../", import.meta.url);
const read = (path: string) => readFileSync(new URL(path, root));

// Width, height and colour type come from the PNG IHDR chunk.
function pngInfo(path: string) {
	const bytes = read(path);
	assert.equal(bytes.toString("latin1", 1, 4), "PNG", `${path} is not a PNG`);
	return {
		width: bytes.readUInt32BE(16),
		height: bytes.readUInt32BE(20),
		hasAlpha: bytes[25] === 4 || bytes[25] === 6,
	};
}

type Icon = { src: string; sizes: string; type: string; purpose: string };

const manifest = JSON.parse(
	read("public/manifest.webmanifest").toString("utf8"),
) as {
	id: string;
	name: string;
	short_name: string;
	start_url: string;
	scope: string;
	display: string;
	background_color: string;
	theme_color: string;
	icons: Icon[];
};

test("the manifest describes an installable standalone app", () => {
	assert.equal(manifest.id, "/");
	assert.equal(manifest.start_url, "/");
	assert.equal(manifest.scope, "/");
	assert.equal(manifest.display, "standalone");
	assert.equal(manifest.short_name, "Marquee");
	assert.ok(manifest.name.length > 0);
	assert.match(manifest.background_color, /^#[0-9a-f]{6}$/);
	assert.match(manifest.theme_color, /^#[0-9a-f]{6}$/);
});

test("every manifest icon exists at its declared size", () => {
	for (const icon of manifest.icons) {
		const info = pngInfo(`public${icon.src}`);
		assert.equal(`${info.width}x${info.height}`, icon.sizes, icon.src);
		assert.equal(icon.type, "image/png");
	}
	for (const purpose of ["any", "maskable", "monochrome"]) {
		for (const size of ["192x192", "512x512"]) {
			assert.ok(
				manifest.icons.some(
					(icon) => icon.purpose === purpose && icon.sizes === size,
				),
				`missing ${purpose} ${size}`,
			);
		}
	}
});

test("maskable and touch icons are opaque and monochrome icons keep alpha", () => {
	for (const icon of manifest.icons) {
		const { hasAlpha } = pngInfo(`public${icon.src}`);
		if (icon.purpose === "maskable") assert.equal(hasAlpha, false, icon.src);
		if (icon.purpose === "monochrome") assert.equal(hasAlpha, true, icon.src);
	}
	const touch = pngInfo("public/apple-touch-icon.png");
	assert.deepEqual(touch, { width: 180, height: 180, hasAlpha: false });
});

test("index.html links the icons and fetches the manifest with credentials", () => {
	const html = read("index.html").toString("utf8");
	assert.match(
		html,
		/<link rel="manifest" href="\/manifest\.webmanifest" crossorigin="use-credentials" \/>/,
	);
	assert.match(
		html,
		/<link rel="icon" href="\/favicon\.svg" type="image\/svg\+xml" \/>/,
	);
	assert.match(html, /<link rel="icon" href="\/favicon\.ico"/);
	assert.match(
		html,
		/<link rel="apple-touch-icon" href="\/apple-touch-icon\.png" \/>/,
	);
	assert.equal(html.match(/<meta name="theme-color"/g)?.length, 2);
	assert.ok(
		read("public/favicon.svg")
			.toString("utf8")
			.includes("prefers-color-scheme:dark"),
	);
});
