"""Benign fixture for fetching and installing a pinned wheel offline."""
import idna

print("Verified Python dependency:", idna.encode("example.com").decode("ascii"))
