// Node's `stream/web`: the classes, which are globals too.
(function (natives, require) {
  "use strict";
  return { ...require("internal/web-streams").classes };
})
