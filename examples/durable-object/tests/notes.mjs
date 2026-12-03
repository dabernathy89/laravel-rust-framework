import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import test from "node:test";

test("each notebook stores its own notes", async () => {
    const notebook = `http://localhost:8787/${randomUUID()}`;
    const notes = `${notebook}/notes`;
    const text = "Today's notes — 東京";
    const store = (text) => fetch(notes, {
        method: "POST",
        headers: { "Content-Type": "application/json", Accept: "application/json" },
        body: JSON.stringify({ text }),
    });

    const invalid = await store("");
    assert.equal(invalid.status, 422);
    assert.ok((await invalid.json()).errors.text.length);

    const created = await store(text);
    assert.equal(created.status, 200);
    assert.deepEqual(await created.json(), { id: 1, text });
    assert.deepEqual(await (await fetch(notes)).json(), [{ id: 1, text }]);
    assert.deepEqual(await (await fetch(`${notebook}-other/notes`)).json(), []);
});
