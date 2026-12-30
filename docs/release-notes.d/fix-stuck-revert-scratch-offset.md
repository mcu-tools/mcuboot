- Fixed swap using scratch and swap using offset asking for a revert
  on every boot when the image to revert to is gone, which stopped
  applications from loading a new update. Swap using move already had
  a fix for this.
