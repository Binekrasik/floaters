//! What Floaters' own windows share between `ThornyUI` and Wayland: key translation, drawing
//! without a GPU, the look the user chose for the shell, and the acrylic and card pushes the
//! compositor's overlays have in common with it.
pub mod acrylic;
pub mod appearance;
pub mod keys;
pub mod press;
pub mod shm;
