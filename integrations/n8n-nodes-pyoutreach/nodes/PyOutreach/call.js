"use strict";

const { NodeApiError } = require("n8n-workflow");

/** One request. `key` makes a repeated one count once. */
async function call(node, method, path, { body, qs, key } = {}) {
  const { url } = await node.getCredentials("pyOutreachApi");
  const options = { method, url: String(url).replace(/\/+$/, "") + path, json: true, qs };
  if (body !== undefined) options.body = body;
  if (key) options.headers = { "Idempotency-Key": key };
  try {
    return await node.helpers.httpRequestWithAuthentication.call(node, "pyOutreachApi", options);
  } catch (error) {
    const said = error?.response?.data?.error ?? error?.context?.data?.error;
    throw new NodeApiError(node.getNode(), error, said ? { message: String(said) } : {});
  }
}

module.exports = { call };
