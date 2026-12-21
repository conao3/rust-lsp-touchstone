import Leanassay
import LeanRustGen.Embed.lsp_touchstone.h3bb0016c750440d9.proved

instance (priority := high) : Plausible.Arbitrary String where
  arbitrary := return String.ofList (← Plausible.Gen.listOf Plausible.Arbitrary.arbitrary)

deriving instance Inhabited for proved.Resolution

#assay proved.resolve

-- The upper split bound distinguishes an offset that advances too slowly.
private theorem splitUpperBound (e : proved.Encoding) (line : String) (n i : Nat)
    (h : proved.resolve e line n = .splitsChar i) :
    n < proved.offset e line (i + 1) :=
  (proved.resolve_split_bounds e line n i h).2.2

#assay proved.offset using proved.resolve_offset_roundtrip proved.resolve_clamps_past_end
  proved.resolve_inside_character splitUpperBound
