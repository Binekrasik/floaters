//! What Floaters' own windows share between `ThornyUI` and Wayland: key translation, drawing
//! without a GPU, the look the user chose for the shell, and the acrylic the compositor's overlays
//! take from it.
pub mod acrylic;
pub mod appearance;
pub mod keys;
pub mod shm;
