"use strict";

class PyOutreachApi {
  name = "pyOutreachApi";
  displayName = "PyOutreach API";
  documentationUrl = "https://github.com/Mullassery/PyOutreach/tree/main/integrations/n8n-nodes-pyoutreach";
  properties = [
    { displayName: "Address", name: "url", type: "string", default: "", placeholder: "https://outreach.example.com", required: true },
    {
      displayName: "API Key", name: "key", type: "string", typeOptions: { password: true }, default: "", required: true,
      description: "Give it only what the workflow needs: engagement.read to look, engagement.execute to send",
    },
  ];
  authenticate = { type: "generic", properties: { headers: { Authorization: "=Bearer {{$credentials.key}}" } } };
  test = { request: { baseURL: "={{$credentials.url}}", url: "/v1/me" } };
}

module.exports = { PyOutreachApi };
