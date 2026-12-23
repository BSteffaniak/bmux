# BMUX fingerprint

A fast hasher with a fixed key, for fingerprints compared within one build:
layouts, identities, image contents. Short keys cost a few instructions a word;
long ones are hashed 64 bytes at a time.

It does not resist chosen inputs. Where someone else chooses them, compare the
inputs when two fingerprints are equal.
