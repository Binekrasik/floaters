//! What Floaters' own windows share between `ThornyUI` and Wayland: key translation, drawing
//! without a GPU, the look the user chose for the shell, and the acrylic, dialog card and card
//! pushes that the shell, the warden and the compositor's overlays have in common.
pub mod acrylic;
pub mod appearance;
pub mod dialog;
pub mod keys;
pub mod press;
pub mod shm;
