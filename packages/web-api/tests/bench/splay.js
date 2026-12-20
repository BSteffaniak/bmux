// Splay: a self-adjusting binary search tree with tree-shaped payloads,
// stressing allocation and the garbage collector (many objects that live a
// while and then die), in the style of Octane's splay, written for this
// harness.
(function () {
  var seed = 49734321;
  function random() {
    seed = ((seed + 0x7ed55d16) + (seed << 12)) & 0xffffffff;
    seed = ((seed ^ 0xc761c23c) ^ (seed >>> 19)) & 0xffffffff;
    seed = ((seed + 0x165667b1) + (seed << 5)) & 0xffffffff;
    seed = ((seed + 0xd3a2646c) ^ (seed << 9)) & 0xffffffff;
    seed = ((seed + 0xfd7046c5) + (seed << 3)) & 0xffffffff;
    seed = ((seed ^ 0xb55a4f09) ^ (seed >>> 16)) & 0xffffffff;
    return (seed & 0xfffffff) / 0x10000000;
  }

  function Node(key, value) {
    this.key = key;
    this.value = value;
    this.left = null;
    this.right = null;
  }

  function SplayTree() { this.root = null; }
  SplayTree.prototype.isEmpty = function () { return !this.root; };
  SplayTree.prototype.insert = function (key, value) {
    if (this.isEmpty()) {
      this.root = new Node(key, value);
      return;
    }
    this.splay(key);
    if (this.root.key == key) return;
    var node = new Node(key, value);
    if (key > this.root.key) {
      node.left = this.root;
      node.right = this.root.right;
      this.root.right = null;
    } else {
      node.right = this.root;
      node.left = this.root.left;
      this.root.left = null;
    }
    this.root = node;
  };
  SplayTree.prototype.remove = function (key) {
    if (this.isEmpty()) throw Error('Key not found: ' + key);
    this.splay(key);
    if (this.root.key != key) throw Error('Key not found: ' + key);
    var removed = this.root;
    if (!this.root.left) {
      this.root = this.root.right;
    } else {
      var right = this.root.right;
      this.root = this.root.left;
      this.splay(key);
      this.root.right = right;
    }
    return removed;
  };
  SplayTree.prototype.find = function (key) {
    if (this.isEmpty()) return null;
    this.splay(key);
    return this.root.key == key ? this.root : null;
  };
  SplayTree.prototype.findMax = function (start) {
    if (this.isEmpty()) return null;
    var current = start || this.root;
    while (current.right) current = current.right;
    return current;
  };
  SplayTree.prototype.findGreatestLessThan = function (key) {
    if (this.isEmpty()) return null;
    this.splay(key);
    if (this.root.key < key) return this.root;
    if (this.root.left) return this.findMax(this.root.left);
    return null;
  };
  SplayTree.prototype.splay = function (key) {
    if (this.isEmpty()) return;
    var dummy, left, right;
    dummy = left = right = new Node(null, null);
    var current = this.root;
    while (true) {
      if (key < current.key) {
        if (!current.left) break;
        if (key < current.left.key) {
          var tmp = current.left;
          current.left = tmp.right;
          tmp.right = current;
          current = tmp;
          if (!current.left) break;
        }
        right.left = current;
        right = current;
        current = current.left;
      } else if (key > current.key) {
        if (!current.right) break;
        if (key > current.right.key) {
          var tmp = current.right;
          current.right = tmp.left;
          tmp.left = current;
          current = tmp;
          if (!current.right) break;
        }
        left.right = current;
        left = current;
        current = current.right;
      } else {
        break;
      }
    }
    left.right = current.left;
    right.left = current.right;
    current.left = dummy.right;
    current.right = dummy.left;
    this.root = current;
  };

  function payload(depth, tag) {
    if (depth == 0) return { array: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9], string: 'String for key ' + tag + ' in leaf node' };
    return { left: payload(depth - 1, tag), right: payload(depth - 1, tag) };
  }

  var tree = new SplayTree();
  var TREE_SIZE = 4000, MODIFICATIONS = 40000, DEPTH = 4;
  function insertNew() {
    var key;
    do { key = random(); } while (tree.find(key) != null);
    tree.insert(key, payload(DEPTH, String(key)));
    return key;
  }
  for (var i = 0; i < TREE_SIZE; i++) insertNew();
  for (var i = 0; i < MODIFICATIONS; i++) {
    var key = insertNew();
    var greatest = tree.findGreatestLessThan(key);
    if (greatest == null) tree.remove(key);
    else tree.remove(greatest.key);
  }
  var count = 0, current = tree.findMax();
  while (current) {
    count++;
    current = tree.findGreatestLessThan(current.key);
  }
  return String(count);
})();
